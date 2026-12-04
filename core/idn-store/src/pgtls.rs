//! The Postgres store's connections over TLS (spec/extensions/idn-store.md §ST.2), with
//! rustls and ring, as the rest of IDN's TLS.
//!
//! The URL says how much is checked, in libpq's words (`sslmode`):
//!
//! - `disable`: plain TCP.
//! - `prefer` (the default): TLS when the server offers it, plain when it doesn't, the
//!   certificate not checked — no protection against a listener in the middle, as libpq's
//!   `prefer` has none.
//! - `require`: TLS, the certificate not checked.
//! - `verify-ca`: TLS, the certificate chain checked against the roots, its name not (a
//!   database reached by address or through a tunnel).
//! - `verify-full`: TLS, chain and name both.
//!
//! The roots are the certificates in the file the URL's `sslrootcert` or the switch
//! `IDN_STORE_CA` names, when one is named — those alone, as libpq does, so that naming
//! an application's own authority really is a pin to it: were the public authorities
//! kept beside it, `verify-ca`, which doesn't check the name, would take any certificate
//! any public authority ever issued. With no file named, the roots are the public
//! authorities (`webpki-roots`, as everywhere else in IDN), for a database on a managed
//! service.
//!
//! A CA file named means its certificates are to be checked against: as libpq does with
//! a root certificate file, `require` then checks the chain as `verify-ca` does, and so
//! does an unset `sslmode` (an explicit `prefer` still checks nothing, as libpq's).
//!
//! sslmode is ignored where there is no host name to check: a Unix socket (as libpq
//! ignores it there: no TLS whatever the mode, when every host of the list is one), and
//! `prefer` with an address alone ([`plan`]).
//!
//! The `postgres` crate's `Config` knows neither `verify-ca`/`verify-full` nor
//! `sslrootcert`, so both are taken out of the URL here and applied by this module. The
//! URL itself is never put in an error (it holds a password); what a message may name is
//! the one thing that is wrong — the `sslmode` word, the host, the CA file's path.

use idn_common::err::{invalid_data, invalid_input};
use postgres::config::SslMode;
use postgres::tls::{ChannelBinding, MakeTlsConnect, TlsConnect, TlsStream};
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, DigitallySignedStruct, RootCertStore, SignatureScheme};
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// How much of the server is checked, from the URL's `sslmode`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Mode {
    /// No TLS.
    Disable,
    /// TLS if the server offers it, nothing checked.
    Prefer,
    /// TLS, nothing checked.
    Require,
    /// TLS, the chain checked.
    VerifyCa,
    /// TLS, the chain and the name checked.
    VerifyFull,
}

impl Mode {
    /// What the `postgres` crate is told (it knows the first three; the checks of the
    /// other two are this module's).
    fn ssl_mode(self) -> SslMode {
        match self {
            Mode::Disable => SslMode::Disable,
            Mode::Prefer => SslMode::Prefer,
            Mode::Require | Mode::VerifyCa | Mode::VerifyFull => SslMode::Require,
        }
    }

    /// libpq's word for the mode.
    pub(crate) fn word(self) -> &'static str {
        match self {
            Mode::Disable => "disable",
            Mode::Prefer => "prefer",
            Mode::Require => "require",
            Mode::VerifyCa => "verify-ca",
            Mode::VerifyFull => "verify-full",
        }
    }
}

/// A URL with the TLS parameters taken out, and what they said.
pub(crate) struct Settings {
    /// The URL the `postgres` crate parses: without `sslmode` and `sslrootcert`.
    pub(crate) url: String,
    pub(crate) mode: Mode,
    /// A file of certificates to trust, those alone in place of the public authorities.
    pub(crate) ca: Option<PathBuf>,
}

/// `sslmode` and `sslrootcert` read and taken out of `url` (either form: a
/// `postgres://` URL or `key=value` words). `IDN_STORE_CA` is the CA file when the URL
/// names none. With a CA file, `require` or no `sslmode` at all is `verify-ca`.
pub(crate) fn settings(url: &str) -> io::Result<Settings> {
    let (clean, taken) = take_out(url, &["sslmode", "sslrootcert"]);
    let mut mode = Mode::Prefer;
    let mut mode_given = false;
    let mut ca = None;
    for (key, value) in taken {
        match key.as_str() {
            "sslmode" => {
                mode_given = true;
                mode = match value.as_str() {
                    "disable" => Mode::Disable,
                    "prefer" => Mode::Prefer,
                    "require" => Mode::Require,
                    "verify-ca" => Mode::VerifyCa,
                    "verify-full" => Mode::VerifyFull,
                    // The value is a word of libpq's, not a secret, so it is named.
                    other => {
                        return Err(invalid_input(format!(
                            "the store's sslmode {other:?}: disable, prefer, require, \
                             verify-ca or verify-full"
                        )));
                    }
                };
            }
            _ => {
                if !value.is_empty() {
                    ca = Some(PathBuf::from(value));
                }
            }
        }
    }
    if ca.is_none()
        && let Some(v) = idn_common::switches::value("IDN_STORE_CA")
        && !v.trim().is_empty()
    {
        ca = Some(PathBuf::from(v.trim()));
    }
    // A root CA named is a wish to have the server checked against it (libpq's
    // `require` with a root file is `verify-ca`): never TLS that checks nothing.
    if ca.is_some() && (!mode_given || mode == Mode::Require) {
        mode = Mode::VerifyCa;
    }
    Ok(Settings {
        url: lower_scheme(clean),
        mode,
        ca,
    })
}

/// A URL's scheme in lower case (the `postgres` crate reads only that; a URL's scheme is
/// either case). Anything else is left alone.
fn lower_scheme(url: String) -> String {
    for p in ["postgres://", "postgresql://"] {
        let n = p.len();
        if url.len() >= n && url.as_bytes()[..n].eq_ignore_ascii_case(p.as_bytes()) {
            if url.as_bytes()[..n] == *p.as_bytes() {
                return url;
            }
            return format!("{p}{}", &url[n..]);
        }
    }
    url
}

/// `url` without the parameters named in `keys`, and those parameters' values (decoded).
/// A URL's query is written again from the parameters kept, each exactly as it was; in
/// the `key = value` form the words taken out are blanked, which that form reads as
/// nothing at all. Anything this doesn't understand is left as it is for the `postgres`
/// crate's parser to report.
fn take_out(url: &str, keys: &[&str]) -> (String, Vec<(String, String)>) {
    let mut taken = Vec::new();
    if let Some(q) = url_query(url) {
        let mut kept: Vec<&str> = Vec::new();
        for p in url_params(url, q) {
            match p.key.as_deref() {
                Some(k) if keys.contains(&k) => {
                    taken.push((k.to_owned(), p.value.unwrap_or_default()));
                }
                // Kept as written, parameters this doesn't read among them.
                _ => kept.push(&url[p.start..p.end]),
            }
        }
        if taken.is_empty() {
            return (url.to_owned(), taken);
        }
        let head = &url[..q - 1];
        let out = match kept.is_empty() {
            true => head.to_owned(),
            false => format!("{head}?{}", kept.join("&")),
        };
        return (out, taken);
    }
    let mut cut: Vec<(usize, usize)> = Vec::new();
    for p in word_params(url) {
        if p.key.as_deref().is_some_and(|k| keys.contains(&k)) {
            taken.push((p.key.unwrap(), p.value.unwrap_or_default()));
            cut.push((p.start, p.end));
        }
    }
    if cut.is_empty() {
        return (url.to_owned(), taken);
    }
    let mut out = String::with_capacity(url.len());
    let mut at = 0;
    for (start, end) in &cut {
        out.push_str(&url[at..*start]);
        out.push(' ');
        at = *end;
    }
    out.push_str(&url[at..]);
    (out, taken)
}

/// One `key=value` of a URL's query or one `key = value` word, and where it is in the
/// string. A piece the parsers would refuse (no `=`, a bad percent escape) has no `key`:
/// it is left where it is, for them to report.
struct Param {
    key: Option<String>,
    value: Option<String>,
    start: usize,
    end: usize,
}

/// Where a `postgres://` URL's query begins (after its `?`), if it has one. The scan is
/// the `postgres` crate's: credentials to the first `@`, then the host to `/` or `?`,
/// then the database name to `?`. The scheme is read in either case, as a URL's is.
fn url_query(url: &str) -> Option<usize> {
    let body = ["postgres://", "postgresql://"].iter().find_map(|p| {
        let n = p.len();
        (url.len() >= n && url.as_bytes()[..n].eq_ignore_ascii_case(p.as_bytes())).then_some(n)
    })?;
    let mut at = match url[body..].find('@') {
        Some(i) => body + i + 1,
        None => body,
    };
    at += url[at..].find(['/', '?'])?;
    if url.as_bytes()[at] == b'/' {
        at += url[at..].find('?')?;
    }
    Some(at + 1)
}

/// The pieces of a URL's query (`k=v&k=v`), each with its key and value percent-decoded.
fn url_params(url: &str, query: usize) -> Vec<Param> {
    let mut out = Vec::new();
    let mut at = query;
    while at < url.len() {
        let end = url[at..].find('&').map_or(url.len(), |i| at + i);
        let decode = |s: &str| idn_common::text::percent_decode(s, false);
        let (key, value) = match url[at..end].find('=') {
            Some(eq) => (decode(&url[at..at + eq]), decode(&url[at + eq + 1..end])),
            None => (None, None),
        };
        out.push(Param {
            key,
            value,
            start: at,
            end,
        });
        at = end + 1;
    }
    out
}

/// The parameters of the `key = value` form, whose values may be quoted with `'` and
/// escaped with `\`, as the `postgres` crate reads them.
fn word_params(s: &str) -> Vec<Param> {
    let cs: Vec<(usize, char)> = s.char_indices().collect();
    let at = |i: usize| cs.get(i).map(|&(_, c)| c);
    let byte = |i: usize| cs.get(i).map_or(s.len(), |&(b, _)| b);
    let mut out = Vec::new();
    let mut i = 0;
    loop {
        while at(i).is_some_and(char::is_whitespace) {
            i += 1;
        }
        let start = byte(i);
        let key_from = i;
        while at(i).is_some_and(|c| !c.is_whitespace() && c != '=') {
            i += 1;
        }
        if i == key_from {
            break;
        }
        let key = s[start..byte(i)].to_owned();
        while at(i).is_some_and(char::is_whitespace) {
            i += 1;
        }
        if at(i) != Some('=') {
            break;
        }
        i += 1;
        while at(i).is_some_and(char::is_whitespace) {
            i += 1;
        }
        let quoted = at(i) == Some('\'');
        if quoted {
            i += 1;
        }
        let mut value = String::new();
        while let Some(c) = at(i) {
            if (quoted && c == '\'') || (!quoted && c.is_whitespace()) {
                break;
            }
            i += 1;
            if c == '\\' {
                match at(i) {
                    Some(c2) => {
                        value.push(c2);
                        i += 1;
                    }
                    None => break,
                }
            } else {
                value.push(c);
            }
        }
        if quoted && at(i) == Some('\'') {
            i += 1;
        }
        out.push(Param {
            key: Some(key),
            value: Some(value),
            start,
            end: byte(i),
        });
    }
    out
}

/// Whether a host of the config is a Unix socket: a directory (`/…`, as the `postgres`
/// crate reads it from either form, `host=` in the query or the percent-encoded
/// authority) or an abstract socket (`@…`, libpq's spelling).
fn is_socket(h: &postgres::config::Host) -> bool {
    match h {
        postgres::config::Host::Tcp(name) => name.starts_with('@') || name.starts_with('/'),
        // A socket path (`Host::Unix`, on Unix only).
        #[allow(unreachable_patterns)]
        _ => true,
    }
}

/// What a connection does about TLS, decided from its mode and its hosts.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Plan {
    /// TLS as the mode asks.
    AsAsked,
    /// No TLS: `disable`, or no host to name (an address alone) under `prefer`.
    Plain,
    /// No TLS because every host is a Unix socket, whatever the mode asked: libpq never
    /// uses TLS on one (the connection doesn't leave the machine), and `require` or
    /// `verify-*` don't fail there.
    PlainSocket,
}

/// The TLS of a connection to `c`'s hosts in `mode`, as libpq does it: `sslmode` is
/// ignored on a Unix socket. The `postgres` crate takes one TLS setting for all the
/// hosts of a list, so a list mixing sockets and TCP keeps the mode asked: its TCP hosts
/// are never reached without the TLS asked for (a socket among them is then tried with
/// TLS, which a mode other than `prefer` fails on, and the next host is tried).
pub(crate) fn plan(mode: Mode, c: &postgres::Config) -> Plan {
    let hosts = c.get_hosts();
    if mode == Mode::Disable {
        return Plan::Plain;
    }
    if !hosts.is_empty() && hosts.iter().all(is_socket) {
        return Plan::PlainSocket;
    }
    // A config with no host name at all (an address in `hostaddr` alone) has none to
    // check a certificate against: `prefer`, which asks for no checks, connects plainly
    // rather than failing, and a mode that does ask is left to fail with the reason.
    if hosts.is_empty() && mode == Mode::Prefer {
        return Plan::Plain;
    }
    Plan::AsAsked
}

/// The first host a connection in `mode` reaches over the network without checking the
/// server's certificate (`disable`, `prefer`, `require`), when it isn't this machine
/// itself (`localhost`, a loopback address); `None` when every connection is checked or
/// stays on this machine.
pub(crate) fn unchecked_remote(mode: Mode, plan: Plan, c: &postgres::Config) -> Option<String> {
    if plan == Plan::PlainSocket || matches!(mode, Mode::VerifyCa | Mode::VerifyFull) {
        return None;
    }
    let local = |h: &str| {
        let h = h.trim_start_matches('[').trim_end_matches(']');
        h.eq_ignore_ascii_case("localhost")
            || h.parse::<std::net::IpAddr>().is_ok_and(|a| a.is_loopback())
    };
    let names = c.get_hosts().iter().filter_map(|h| match h {
        postgres::config::Host::Tcp(n) if !is_socket(h) => Some(n.clone()),
        _ => None,
    });
    let addrs = c.get_hostaddrs().iter().map(|a| a.to_string());
    names.chain(addrs).find(|h| !local(h))
}

/// rustls with ring, as the rest of IDN's TLS.
fn provider() -> Arc<CryptoProvider> {
    static P: OnceLock<Arc<CryptoProvider>> = OnceLock::new();
    P.get_or_init(|| Arc::new(rustls::crypto::ring::default_provider()))
        .clone()
}

/// The certificates in `ca` when one is named — those alone, as libpq's `sslrootcert`;
/// else the public authorities.
fn roots(ca: Option<&Path>) -> io::Result<RootCertStore> {
    let Some(path) = ca else {
        return Ok(RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        });
    };
    let text = std::fs::read_to_string(path)
        .map_err(|e| idn_common::err::other(format_args!("{}: {e}", path.display())))?;
    let certs = pem_certificates(&text)
        .map_err(|e| invalid_data(format!("{}: {e}", path.display())))?;
    if certs.is_empty() {
        return Err(invalid_data(format!(
            "{}: no certificate in it (PEM expected)",
            path.display()
        )));
    }
    let mut store = RootCertStore::empty();
    for der in certs {
        store
            .add(CertificateDer::from(der))
            .map_err(|e| invalid_data(format!("{}: {e}", path.display())))?;
    }
    Ok(store)
}

/// Every `-----BEGIN CERTIFICATE-----` block of `pem`, as DER. Anything else in the file
/// (comments, other blocks) is passed over; a certificate block that isn't base64 is an
/// error, never one certificate quietly missing from the roots.
fn pem_certificates(pem: &str) -> Result<Vec<Vec<u8>>, String> {
    const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
    const END: &str = "-----END CERTIFICATE-----";
    let mut out = Vec::new();
    let mut rest = pem;
    while let Some(b) = rest.find(BEGIN) {
        let body = &rest[b + BEGIN.len()..];
        let Some(e) = body.find(END) else {
            return Err(format!("certificate {}: no END line", out.len() + 1));
        };
        let base64: String = body[..e].split_whitespace().collect();
        let der = idn_common::text::unbase64(&base64)
            .ok_or_else(|| format!("certificate {}: not base64", out.len() + 1))?;
        out.push(der);
        rest = &body[e + END.len()..];
    }
    Ok(out)
}

/// The TLS of a store's connections: made once, used by every connection of it.
#[derive(Clone)]
pub(crate) struct Tls {
    config: Arc<rustls::ClientConfig>,
    mode: Mode,
}

impl Tls {
    /// The TLS for this mode (never [`Mode::Disable`]: that connection has none).
    pub(crate) fn new(mode: Mode, ca: Option<&Path>) -> io::Result<Tls> {
        let provider = provider();
        let builder = rustls::ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .map_err(io::Error::other)?;
        let config = match mode {
            Mode::VerifyFull => builder
                .with_root_certificates(roots(ca)?)
                .with_no_client_auth(),
            Mode::VerifyCa => {
                let inner = WebPkiServerVerifier::builder_with_provider(
                    Arc::new(roots(ca)?),
                    provider.clone(),
                )
                .build()
                .map_err(|e| io::Error::other(e.to_string()))?;
                builder
                    .dangerous()
                    .with_custom_certificate_verifier(Arc::new(ChainOnly(inner)))
                    .with_no_client_auth()
            }
            // `prefer` and `require` encrypt without checking, as libpq's do.
            _ => builder
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(NoCheck(provider)))
                .with_no_client_auth(),
        };
        Ok(Tls {
            config: Arc::new(config),
            mode,
        })
    }

    /// What the `postgres` crate is told about this connection's TLS.
    pub(crate) fn ssl_mode(&self) -> SslMode {
        self.mode.ssl_mode()
    }
}

impl<S> MakeTlsConnect<S> for Tls
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    type Stream = Stream<S>;
    type TlsConnect = Connect;
    type Error = io::Error;

    fn make_tls_connect(&mut self, domain: &str) -> io::Result<Connect> {
        // The `postgres` crate has no host name for a Unix socket; such a connection
        // never reaches TLS (the store doesn't ask for it over one).
        let name = match domain.is_empty() {
            true => None,
            false => Some(
                ServerName::try_from(domain)
                    .map_err(|_| {
                        invalid_input(format!(
                            "the store's database at {domain:?}: not a host TLS can name"
                        ))
                    })?
                    .to_owned(),
            ),
        };
        Ok(Connect {
            config: self.config.clone(),
            name,
        })
    }
}

/// One connection's TLS.
pub(crate) struct Connect {
    config: Arc<rustls::ClientConfig>,
    name: Option<ServerName<'static>>,
}

impl<S> TlsConnect<S> for Connect
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    type Stream = Stream<S>;
    type Error = io::Error;
    type Future = Pin<Box<dyn Future<Output = io::Result<Stream<S>>> + Send>>;

    fn connect(self, stream: S) -> Self::Future {
        Box::pin(async move {
            let Some(name) = self.name else {
                return Err(invalid_input(
                    "the store's database has no host name for TLS (a Unix socket)",
                ));
            };
            let s = tokio_rustls::TlsConnector::from(self.config)
                .connect(name, stream)
                .await?;
            Ok(Stream(s))
        })
    }
}

/// A connection inside TLS.
pub(crate) struct Stream<S>(tokio_rustls::client::TlsStream<S>);

impl<S> AsyncRead for Stream<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl<S> AsyncWrite for Stream<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

impl<S> TlsStream for Stream<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    /// `tls-server-end-point` (RFC 5929), so a server that asks for channel binding
    /// (`scram-sha-256-plus`) is answered: the server certificate's hash, taken with the
    /// hash its signature was made with.
    fn channel_binding(&self) -> ChannelBinding {
        let der = self
            .0
            .get_ref()
            .1
            .peer_certificates()
            .and_then(<[CertificateDer<'_>]>::first);
        match der.and_then(|c| end_point(c.as_ref())) {
            Some(b) => ChannelBinding::tls_server_end_point(b),
            None => ChannelBinding::none(),
        }
    }
}

/// The hash of a certificate for `tls-server-end-point`: its signature's hash, SHA-256
/// where that is MD5 or SHA-1 (RFC 5929 §4.1). `None` for a signature this doesn't know
/// (Ed25519 and RSASSA-PSS, whose hash isn't in the algorithm's own number) or a
/// certificate it can't read: no binding at all, so a server asking for one is told it
/// has none, rather than given a hash made with a guessed algorithm.
fn end_point(der: &[u8]) -> Option<Vec<u8>> {
    let alg = match signature_oid(der)? {
        // sha256WithRSAEncryption, ecdsa-with-SHA256, and (RFC 5929 §4.1) the ones made
        // with MD5 or SHA-1: md5WithRSAEncryption, sha1WithRSAEncryption, ecdsa-with-SHA1.
        [0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0b]
        | [0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02]
        | [0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x04]
        | [0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x05]
        | [0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x01] => &ring::digest::SHA256,
        // sha384WithRSAEncryption, ecdsa-with-SHA384.
        [0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0c]
        | [0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x03] => &ring::digest::SHA384,
        // sha512WithRSAEncryption, ecdsa-with-SHA512.
        [0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0d]
        | [0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x04] => &ring::digest::SHA512,
        _ => return None,
    };
    Some(ring::digest::digest(alg, der).as_ref().to_vec())
}

/// A certificate's `signatureAlgorithm` OID (the second element of the outer SEQUENCE).
fn signature_oid(der: &[u8]) -> Option<&[u8]> {
    /// One DER element: its tag, its contents, and what follows it.
    fn tlv(b: &[u8]) -> Option<(u8, &[u8], &[u8])> {
        let (&tag, b) = b.split_first()?;
        let (&first, b) = b.split_first()?;
        let (len, b) = if first < 0x80 {
            (first as usize, b)
        } else {
            let n = (first & 0x7f) as usize;
            if n == 0 || n > 4 || b.len() < n {
                return None;
            }
            let mut len = 0usize;
            for &c in &b[..n] {
                len = (len << 8) | c as usize;
            }
            (len, &b[n..])
        };
        if b.len() < len {
            return None;
        }
        Some((tag, &b[..len], &b[len..]))
    }
    let (_, cert, _) = tlv(der)?;
    let (_, _, after_tbs) = tlv(cert)?;
    let (_, alg, _) = tlv(after_tbs)?;
    let (tag, oid, _) = tlv(alg)?;
    (tag == 0x06).then_some(oid)
}

/// `verify-ca`: the chain checked against the roots, the name not.
#[derive(Debug)]
struct ChainOnly(Arc<WebPkiServerVerifier>);

impl ServerCertVerifier for ChainOnly {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        name: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        match self
            .0
            .verify_server_cert(end_entity, intermediates, name, ocsp, now)
        {
            Err(rustls::Error::InvalidCertificate(
                CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. },
            )) => Ok(ServerCertVerified::assertion()),
            other => other,
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.0.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.0.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_verify_schemes()
    }
}

/// `prefer` and `require`: the connection is encrypted, the server not checked (libpq's
/// own behaviour for those two).
#[derive(Debug)]
struct NoCheck(Arc<CryptoProvider>);

impl ServerCertVerifier for NoCheck {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_unchecked_network_database_is_warned_of() {
        let at = |url: &str| {
            let s = settings(url).unwrap();
            let c: postgres::Config = s.url.parse().unwrap();
            unchecked_remote(s.mode, plan(s.mode, &c), &c)
        };
        assert_eq!(at("postgres://u@db.example/x").as_deref(), Some("db.example"));
        assert_eq!(at("postgres://u@db.example/x?sslmode=require").as_deref(), Some("db.example"));
        assert_eq!(at("postgres://u@db.example/x?sslmode=verify-full"), None);
        assert_eq!(at("postgres://u@localhost/x"), None);
        assert_eq!(at("postgres://u@127.0.0.1/x"), None);
        assert_eq!(at("postgres://u@[::1]/x"), None);
        assert_eq!(at("host=/run/postgresql dbname=x"), None);
    }

    #[test]
    fn a_url_keeps_everything_but_the_tls_parameters() {
        let s = settings(
            "postgres://u:p%40ss@db.example:5432/idn?sslmode=verify-full&sslrootcert=%2Ftmp%2Fca.pem&application_name=x",
        )
        .unwrap();
        assert_eq!(
            s.url,
            "postgres://u:p%40ss@db.example:5432/idn?application_name=x"
        );
        assert_eq!(s.mode, Mode::VerifyFull);
        assert_eq!(s.ca.as_deref(), Some(Path::new("/tmp/ca.pem")));
        // The only parameters: the `?` goes too.
        let s = settings("postgres://db/idn?sslmode=require").unwrap();
        assert_eq!(s.url, "postgres://db/idn");
        assert_eq!(s.mode, Mode::Require);
        assert!(s.ca.is_none());
        // None of them: the URL is untouched, and `prefer` is the default.
        let s = settings("postgres://u@db/idn").unwrap();
        assert_eq!(s.url, "postgres://u@db/idn");
        assert_eq!(s.mode, Mode::Prefer);
        // A password with an `@` and a `?` in it isn't mistaken for the query.
        let s = settings("postgres://u:a%3Fb@db/idn?sslmode=disable").unwrap();
        assert_eq!(s.url, "postgres://u:a%3Fb@db/idn");
        assert_eq!(s.mode, Mode::Disable);
        assert!(settings("postgres://db/idn?sslmode=sort-of").is_err());
    }

    /// Every other parameter comes out exactly as it went in: a value with a space in it
    /// (`options=-c statement_timeout=60s`, which libpq's URLs allow) is one value still,
    /// and a piece this doesn't read is left for the `postgres` crate to report.
    #[test]
    fn what_is_kept_is_kept_as_written() {
        let s = settings(
            "postgres://db/idn?options=-c statement_timeout=60s&sslmode=require&application_name=my server",
        )
        .unwrap();
        assert_eq!(
            s.url,
            "postgres://db/idn?options=-c statement_timeout=60s&application_name=my server"
        );
        let c: postgres::Config = s.url.parse().unwrap();
        assert_eq!(c.get_options(), Some("-c statement_timeout=60s"));
        assert_eq!(c.get_application_name(), Some("my server"));
        // A piece with no `=` stays where it was.
        let s = settings("postgres://db/idn?sslmode=disable&nonsense").unwrap();
        assert_eq!(s.url, "postgres://db/idn?nonsense");
        // An upper-case scheme is a URL all the same, and the crate reads only lower.
        let s = settings("POSTGRES://db/idn?sslmode=verify-ca").unwrap();
        assert_eq!(s.url, "postgres://db/idn");
        assert_eq!(s.mode, Mode::VerifyCa);
    }

    /// As libpq: a root CA file named makes `require` (and no `sslmode`) check the chain;
    /// a mode asked for otherwise is kept.
    #[test]
    fn a_ca_file_means_the_chain_is_checked() {
        let s = settings("postgres://db/idn?sslmode=require&sslrootcert=/tmp/ca.pem").unwrap();
        assert_eq!(s.mode, Mode::VerifyCa);
        let s = settings("host=db sslrootcert=/tmp/ca.pem").unwrap();
        assert_eq!(s.mode, Mode::VerifyCa);
        for (word, mode) in [
            ("verify-full", Mode::VerifyFull),
            ("verify-ca", Mode::VerifyCa),
            ("prefer", Mode::Prefer),
            ("disable", Mode::Disable),
        ] {
            let s = settings(&format!("host=db sslmode={word} sslrootcert=/tmp/ca.pem")).unwrap();
            assert_eq!(s.mode, mode, "{word}");
        }
    }

    #[test]
    fn the_key_value_form_keeps_everything_but_the_tls_parameters() {
        let s = settings("host=db.example port=5432 sslmode=verify-ca dbname=idn").unwrap();
        assert_eq!(s.url, "host=db.example port=5432   dbname=idn");
        assert_eq!(s.mode, Mode::VerifyCa);
        let s = settings("host=db sslrootcert='/tmp/my ca.pem' sslmode=verify-full").unwrap();
        assert_eq!(s.mode, Mode::VerifyFull);
        assert_eq!(s.ca.as_deref(), Some(Path::new("/tmp/my ca.pem")));
        assert_eq!(s.url.trim(), "host=db");
        // A password holding a space (quoted) stays as it is.
        let s = settings("host=db password='a b' sslmode=require").unwrap();
        assert_eq!(s.url.trim_end(), "host=db password='a b'");
        assert_eq!(s.mode, Mode::Require);
        // A path that isn't ASCII comes out as it went in.
        let s = settings("host=db sslrootcert=/srv/café/ca.pem sslmode=verify-ca").unwrap();
        assert_eq!(s.ca.as_deref(), Some(Path::new("/srv/café/ca.pem")));
        assert_eq!(s.url.trim(), "host=db");
    }

    #[test]
    fn what_is_left_still_parses() {
        for url in [
            "postgres://u:p@db:5432/idn?sslmode=verify-full&sslrootcert=/tmp/ca.pem",
            "postgres://db/idn?application_name=a&sslmode=require",
            "host=db dbname=idn sslmode=verify-ca sslrootcert=/tmp/ca.pem user=u",
            "host=/var/run/postgresql dbname=idn sslmode=prefer",
        ] {
            let s = settings(url).unwrap();
            let c: postgres::Config = s.url.parse().unwrap();
            assert!(!c.get_hosts().is_empty(), "{url}");
        }
    }

    /// As libpq: a Unix socket never takes TLS, whatever `sslmode` says, in every form
    /// a socket is written; a TCP host gets what was asked.
    #[test]
    fn a_unix_socket_connects_without_tls_whatever_the_mode() {
        let plan_of = |url: &str| {
            let s = settings(url).unwrap();
            let c: postgres::Config = s.url.parse().unwrap();
            plan(s.mode, &c)
        };
        for mode in ["require", "verify-ca", "verify-full", "prefer"] {
            for url in [
                format!("postgres://idn:pw@/idn?host=/var/run/postgresql&sslmode={mode}&sslrootcert=/tmp/ca.pem"),
                format!("postgres://idn:pw@%2Fvar%2Frun%2Fpostgresql/idn?sslmode={mode}"),
                format!("host=/var/run/postgresql dbname=idn sslmode={mode}"),
                format!("host=@pgsock dbname=idn sslmode={mode}"),
                format!("host=/run/a,/run/b dbname=idn sslmode={mode}"),
            ] {
                assert_eq!(plan_of(&url), Plan::PlainSocket, "{url}");
            }
        }
        assert_eq!(
            plan_of("host=/var/run/postgresql sslmode=disable"),
            Plan::Plain
        );
        // A TCP host keeps the mode asked, alone or in a list with a socket.
        for url in [
            "postgres://idn@db.example/idn?sslmode=verify-full",
            "host=db.example sslmode=require",
            "host=/var/run/postgresql,db.example sslmode=verify-full",
            "postgres://idn@db.example/idn?sslmode=prefer",
        ] {
            assert_eq!(plan_of(url), Plan::AsAsked, "{url}");
        }
        assert_eq!(plan_of("host=db.example sslmode=disable"), Plan::Plain);
        // An address alone has no name: `prefer` goes plain, a mode that checks doesn't.
        assert_eq!(plan_of("hostaddr=127.0.0.1 sslmode=prefer"), Plan::Plain);
        assert_eq!(
            plan_of("hostaddr=127.0.0.1 sslmode=verify-full"),
            Plan::AsAsked
        );
    }

    #[test]
    fn certificates_come_out_of_a_pem_file() {
        let der = vec![0x30, 0x03, 0x02, 0x01, 0x07];
        let pem = format!(
            "# a comment\n-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
            idn_common::text::base64(&der)
        );
        assert_eq!(pem_certificates(&pem).unwrap(), vec![der]);
        assert!(pem_certificates("nothing here").unwrap().is_empty());
        // A damaged certificate is an error, not one quietly left out of the roots.
        let bad = "-----BEGIN CERTIFICATE-----\nnot base64!\n-----END CERTIFICATE-----\n";
        assert!(pem_certificates(bad).is_err());
    }

    #[test]
    fn the_end_point_hash_follows_the_signature() {
        // A certificate's shape: SEQUENCE { tbs, SEQUENCE { OID }, … }.
        let cert = |oid: &[u8]| {
            let alg = [&[0x30, oid.len() as u8 + 2, 0x06, oid.len() as u8], oid].concat();
            let tbs = [0x30, 0x01, 0x00];
            let body = [tbs.as_slice(), &alg].concat();
            [&[0x30, body.len() as u8], body.as_slice()].concat()
        };
        let sha384 = cert(&[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0c]);
        assert_eq!(end_point(&sha384).unwrap().len(), 48);
        let sha256 = cert(&[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0b]);
        assert_eq!(end_point(&sha256).unwrap().len(), 32);
        // SHA-1: SHA-256 instead (RFC 5929 §4.1).
        let sha1 = cert(&[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x05]);
        assert_eq!(end_point(&sha1).unwrap().len(), 32);
        // Ed25519: the hash isn't in the number, so no binding at all.
        assert_eq!(end_point(&cert(&[0x2b, 0x65, 0x70])), None);
        // Not a certificate at all: none, and no panic.
        assert_eq!(end_point(&[1, 2, 3]), None);
    }
}
