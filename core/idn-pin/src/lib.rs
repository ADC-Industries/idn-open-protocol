//! The pinned-certificate TLS check of IDN's phone-side libraries: idn-iem's receiver (a
//! phone reaching a desk) and idn-voice-client (a handset reaching IDN Voice). Both depend
//! on nothing of IDN's own, so that they build for Android and iOS alone; this crate is
//! rustls and ring only, so they can share the check instead of each keeping a copy.
//!
//! A [`Pin`] trusts a server certificate that is, in this order:
//! 1. the pinned certificate itself ([`Pin::certificate`]);
//! 2. one with the pinned SHA-256 ([`Pin::sha256`]);
//! 3. one the pinned certificate signed (a site CA), if it is one of the site's
//!    certificates for a machine's HTTPS ports: one whose subjectAltName has a URI
//!    starting `urn:idn:lan:` (idn-extensions.md §E.10.11). The name isn't checked, as
//!    phones reach machines by address and every machine the site CA signed is the
//!    site's. The CA flag isn't checked either: signing with a pinned server
//!    certificate's key needs that key, which already lets one be that server. Any other
//!    certificate the site CA signed (a device certificate: `urn:idn:fp:`, no DNS name,
//!    valid until 9999) is refused as one it didn't sign. A LAN certificate lives 7 days
//!    and a revoked machine can't renew it, so a revoked machine stops passing within 7
//!    days. With [`Pin::machine`], only the certificate of that machine: any other machine
//!    of the site answering at its address (or having taken its name) is refused, which a
//!    client that sends a token or a password wants;
//! 4. one a public authority vouches for, name checked ([`Pin::public_authorities`]: a
//!    server behind a tunnel).
//!
//! Anything else is refused: with the public authorities' error when they are asked, else
//! with the pinned certificate's (one it signed but that fails, e.g. expired), else, for
//! a certificate nothing pinned signed, with [`Pin::refusal`]'s error (default: unknown
//! issuer).
//!
//! What IDN reads of a certificate without checking it is here too, for the crates that
//! need no more than rustls and ring: the certificates of a PEM file ([`pem_certificates`]),
//! the algorithm of a signature ([`signature_algorithm`]), the site's mark for a machine's
//! HTTPS certificate; and the check that passes over the name ([`ChainOnly`]). (A
//! certificate the site CA issued is read and checked by the protocol library's `trust::pki`,
//! with a full X.509 parser.)

use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, DigitallySignedStruct, RootCertStore, SignatureScheme};
use std::sync::Arc;

/// The SHA-256 of `b`. A fingerprint is one of a certificate or one of a key:
/// [`CertFingerprint`], [`KeyFingerprint`].
pub fn sha256(b: &[u8]) -> [u8; 32] {
    let d = ring::digest::digest(&ring::digest::SHA256, b);
    let mut out = [0u8; 32];
    out.copy_from_slice(d.as_ref());
    out
}

/// A SHA-256 as people and servers write it: 64 hex digits, any case, with colons or
/// spaces between them if wanted, spaces around. Anything else (another character, more
/// or fewer digits) is `None`.
pub fn parse_fingerprint(s: &str) -> Option<[u8; 32]> {
    let mut digits = Vec::with_capacity(64);
    for c in s.trim().chars() {
        match c {
            ':' | ' ' => {}
            c => digits.push(c.to_digit(16)? as u8),
        }
    }
    if digits.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (o, pair) in out.iter_mut().zip(digits.chunks(2)) {
        *o = (pair[0] << 4) | pair[1];
    }
    Some(out)
}

/// The SHA-256 of a whole certificate (its DER): what a client pins of one server's
/// certificate (`cert_sha256`, the desk's printed fingerprint). A renewed certificate has
/// another, though its key stays. Not a [`KeyFingerprint`]: neither is taken for the other.
///
/// ```compile_fail
/// let key = idn_pin::KeyFingerprint::from_bytes([0; 32]);
/// let _ = idn_pin::Pin::new(idn_pin::crypto_provider()).sha256(key);
/// ```
///
/// Written `AA:BB:…`, as people compare it with what a browser shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CertFingerprint([u8; 32]);

impl CertFingerprint {
    /// Of the certificate `der`.
    pub fn of(der: &[u8]) -> CertFingerprint {
        CertFingerprint(sha256(der))
    }

    /// One already read, known to be of a whole certificate.
    pub fn from_bytes(sha256: [u8; 32]) -> CertFingerprint {
        CertFingerprint(sha256)
    }

    /// As people and servers write it ([`parse_fingerprint`]).
    pub fn parse(s: &str) -> Option<CertFingerprint> {
        parse_fingerprint(s).map(CertFingerprint)
    }

    /// The 32 bytes.
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl std::fmt::Display for CertFingerprint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (i, b) in self.0.iter().enumerate() {
            if i > 0 {
                f.write_str(":")?;
            }
            write!(f, "{b:02X}")?;
        }
        Ok(())
    }
}

/// The SHA-256 of a public key (its DER SubjectPublicKeyInfo): the name of a machine, a
/// device or a site CA (idn-extensions.md §E.10.1), the same for every certificate of the
/// key. Not a [`CertFingerprint`]: neither is taken for the other.
///
/// ```compile_fail
/// let cert = idn_pin::CertFingerprint::from_bytes([0; 32]);
/// let _ = idn_pin::Pin::new(idn_pin::crypto_provider()).machine(cert);
/// ```
///
/// Written as 64 lower-case hex digits, as a site lists its machines.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct KeyFingerprint([u8; 32]);

impl KeyFingerprint {
    /// Of the key whose DER SubjectPublicKeyInfo is `spki`.
    pub fn of_spki(spki: &[u8]) -> KeyFingerprint {
        KeyFingerprint(sha256(spki))
    }

    /// One already read, known to be of a key.
    pub fn from_bytes(sha256: [u8; 32]) -> KeyFingerprint {
        KeyFingerprint(sha256)
    }

    /// As people and servers write it ([`parse_fingerprint`]).
    pub fn parse(s: &str) -> Option<KeyFingerprint> {
        parse_fingerprint(s).map(KeyFingerprint)
    }

    /// The 32 bytes.
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl std::fmt::Display for KeyFingerprint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.iter().try_for_each(|b| write!(f, "{b:02x}"))
    }
}

/// The URI that marks a certificate for a machine's HTTPS ports (its device fingerprint
/// follows).
const LAN_URN: &[u8] = b"urn:idn:lan:";

/// What follows `urn:idn:lan:` in a URI of the subjectAltName of the certificate `der` (the
/// machine's fingerprint, in hex). `None`: no such URI, nothing after it, or not DER.
fn lan_machine(der: &[u8]) -> Option<&[u8]> {
    lan_marker(der).flatten()
}

/// Whether [`tlv`] takes an element whose tag's number doesn't fit its one byte.
#[derive(Clone, Copy, PartialEq, Eq)]
enum HighTags {
    /// Refused: what follows isn't read as a length.
    Refused,
    /// Its first byte taken for the whole tag.
    Taken,
}

/// One DER element of `b`: its tag (one byte), its contents and what follows it. `None` when
/// it doesn't fit.
fn tlv(b: &[u8], high: HighTags) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, b) = b.split_first()?;
    if high == HighTags::Refused && tag & 0x1f == 0x1f {
        return None;
    }
    let (&first, mut b) = b.split_first()?;
    let len = if first < 0x80 {
        first as usize
    } else {
        let n = (first & 0x7f) as usize;
        if n == 0 || n > 4 || b.len() < n {
            return None;
        }
        let len = b[..n].iter().fold(0usize, |l, &d| (l << 8) | d as usize);
        b = &b[n..];
        len
    };
    if b.len() < len {
        return None;
    }
    Some((tag, &b[..len], &b[len..]))
}

fn lan_marker(der: &[u8]) -> Option<Option<&[u8]>> {
    const SEQUENCE: u8 = 0x30;
    fn tlv(b: &[u8]) -> Option<(u8, &[u8], &[u8])> {
        crate::tlv(b, HighTags::Refused)
    }
    // 2.5.29.17, subjectAltName.
    const SAN: &[u8] = &[0x55, 0x1d, 0x11];
    let (SEQUENCE, cert, _) = tlv(der)? else {
        return None;
    };
    let (SEQUENCE, mut tbs, _) = tlv(cert)? else {
        return None;
    };
    // The TBSCertificate's fields; the extensions are its [3].
    while !tbs.is_empty() {
        let (tag, field, rest) = tlv(tbs)?;
        tbs = rest;
        if tag != 0xa3 {
            continue;
        }
        let (SEQUENCE, mut exts, _) = tlv(field)? else {
            return None;
        };
        while !exts.is_empty() {
            let (SEQUENCE, ext, rest) = tlv(exts)? else {
                return None;
            };
            exts = rest;
            let (0x06, oid, rest) = tlv(ext)? else {
                return None;
            };
            if oid != SAN {
                continue;
            }
            // `critical` (a BOOLEAN) may come before the value (an OCTET STRING).
            let (mut tag, mut value, rest) = tlv(rest)?;
            if tag == 0x01 {
                (tag, value, _) = tlv(rest)?;
            }
            if tag != 0x04 {
                return None;
            }
            let (SEQUENCE, mut names, _) = tlv(value)? else {
                return None;
            };
            while !names.is_empty() {
                let (tag, name, rest) = tlv(names)?;
                names = rest;
                // [6] uniformResourceIdentifier.
                if tag == 0x86
                    && let Some(m) = name.strip_prefix(LAN_URN).filter(|m| !m.is_empty())
                {
                    return Some(Some(m));
                }
            }
        }
    }
    Some(None)
}

/// The OID (its DER contents) of the algorithm the certificate `der` was signed with: its
/// `signatureAlgorithm`, the second element of the outer SEQUENCE. `None`: not read as one.
pub fn signature_algorithm(der: &[u8]) -> Option<&[u8]> {
    fn tlv(b: &[u8]) -> Option<(u8, &[u8], &[u8])> {
        crate::tlv(b, HighTags::Taken)
    }
    let (_, cert, _) = tlv(der)?;
    let (_, _, after_tbs) = tlv(cert)?;
    let (_, alg, _) = tlv(after_tbs)?;
    let (tag, oid, _) = tlv(alg)?;
    (tag == 0x06).then_some(oid)
}

/// Every `-----BEGIN CERTIFICATE-----` block of `pem`, as DER, its base64 read by `unbase64`
/// (given without white space). Anything else in the file (comments, other blocks) is passed
/// over; a certificate block that isn't base64 is an error, never one certificate quietly
/// missing.
pub fn pem_certificates(
    pem: &str,
    unbase64: impl Fn(&str) -> Option<Vec<u8>>,
) -> Result<Vec<Vec<u8>>, String> {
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
        let der = unbase64(&base64)
            .ok_or_else(|| format!("certificate {}: not base64", out.len() + 1))?;
        out.push(der);
        rest = &body[e + END.len()..];
    }
    Ok(out)
}

/// `end_entity` checked against `roots`, whatever name the server was reached by: its chain,
/// dates and use.
fn chain_only(
    roots: &WebPkiServerVerifier,
    end_entity: &CertificateDer<'_>,
    intermediates: &[CertificateDer<'_>],
    name: &ServerName<'_>,
    ocsp: &[u8],
    now: UnixTime,
) -> Result<ServerCertVerified, rustls::Error> {
    match roots.verify_server_cert(end_entity, intermediates, name, ocsp, now) {
        Err(rustls::Error::InvalidCertificate(
            CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. },
        )) => Ok(ServerCertVerified::assertion()),
        other => other,
    }
}

/// The chain checked against these roots, the name not: a server reached by address or
/// through a tunnel.
#[derive(Debug)]
pub struct ChainOnly(pub Arc<WebPkiServerVerifier>);

impl ServerCertVerifier for ChainOnly {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        name: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        chain_only(&self.0, end_entity, intermediates, name, ocsp, now)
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

/// The check: what is pinned, and what else (if anything) is trusted. Build it with
/// [`Pin::new`] and the methods below; give it to rustls with
/// `ClientConfig::builder_with_provider(..).dangerous().with_custom_certificate_verifier`.
#[derive(Debug)]
pub struct Pin {
    cert: Option<Vec<u8>>,
    sha256: Option<CertFingerprint>,
    /// The pinned certificate as the one root.
    signed_by: Option<Arc<WebPkiServerVerifier>>,
    /// The one machine whose certificate signed by it is trusted; `None`: any.
    machine: Option<KeyFingerprint>,
    authorities: Option<Arc<WebPkiServerVerifier>>,
    refusal: rustls::Error,
    provider: Arc<CryptoProvider>,
}

impl Pin {
    /// Trusts nothing yet; signatures are checked with `provider`'s algorithms.
    pub fn new(provider: Arc<CryptoProvider>) -> Pin {
        Pin {
            cert: None,
            sha256: None,
            signed_by: None,
            machine: None,
            authorities: None,
            refusal: rustls::Error::InvalidCertificate(CertificateError::UnknownIssuer),
            provider,
        }
    }

    /// Trusts the certificate with this SHA-256.
    pub fn sha256(mut self, fingerprint: CertFingerprint) -> Pin {
        self.sha256 = Some(fingerprint);
        self
    }

    /// Trusts this certificate (DER), and every certificate for a machine's HTTPS ports
    /// (`urn:idn:lan:`) it signed, whatever its name (a site CA's machines; one alone with
    /// [`machine`](Self::machine)).
    pub fn certificate(mut self, der: Vec<u8>) -> Pin {
        let mut roots = RootCertStore::empty();
        self.signed_by = roots
            .add(CertificateDer::from(der.clone()))
            .ok()
            .and_then(|_| {
                WebPkiServerVerifier::builder_with_provider(Arc::new(roots), self.provider.clone())
                    .build()
                    .ok()
            });
        self.cert = Some(der);
        self
    }

    /// Of the certificates the pinned one signed, trusts only those of the machine with this
    /// fingerprint (the site's name for it, as in its list of machines).
    pub fn machine(mut self, fingerprint: KeyFingerprint) -> Pin {
        self.machine = Some(fingerprint);
        self
    }

    /// Whether `der`, before its signature is looked at, is a certificate the pinned one may
    /// vouch for: for a machine's HTTPS ports, and for the machine asked for.
    fn for_our_machine(&self, der: &[u8]) -> bool {
        lan_machine(der).is_some_and(|m| match &self.machine {
            None => true,
            Some(ours) => {
                std::str::from_utf8(m)
                    .ok()
                    .and_then(KeyFingerprint::parse)
                    .as_ref()
                    == Some(ours)
            }
        })
    }

    /// Trusts what these authorities vouch for, name checked (e.g. `webpki-roots`' public
    /// ones, for a server behind a tunnel).
    pub fn public_authorities(mut self, roots: RootCertStore) -> Result<Pin, rustls::Error> {
        let v = WebPkiServerVerifier::builder_with_provider(Arc::new(roots), self.provider.clone())
            .build()
            .map_err(|e| rustls::Error::General(e.to_string()))?;
        self.authorities = Some(v);
        Ok(self)
    }

    /// The error a certificate nothing vouches for gets (when no public authorities are
    /// asked; theirs is given otherwise).
    pub fn refusal(mut self, e: rustls::Error) -> Pin {
        self.refusal = e;
        self
    }
}

impl ServerCertVerifier for Pin {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        name: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if self
            .cert
            .as_ref()
            .is_some_and(|c| c.as_slice() == end_entity.as_ref())
        {
            return Ok(ServerCertVerified::assertion());
        }
        if self
            .sha256
            .is_some_and(|p| p == CertFingerprint::of(end_entity.as_ref()))
        {
            return Ok(ServerCertVerified::assertion());
        }
        let mut signed_err = None;
        // Only a certificate for a machine's HTTPS ports (the one asked for's) goes the pinned CA's way; any
        // other is treated as one it didn't sign.
        if let Some(v) = self
            .signed_by
            .as_ref()
            .filter(|_| self.for_our_machine(end_entity.as_ref()))
        {
            match chain_only(v, end_entity, intermediates, name, ocsp, now) {
                Ok(ok) => return Ok(ok),
                // Not signed by it: the refusal's error, not webpki's. (Webpki matches an
                // issuer by name, so a renewed certificate with the same name as the pinned
                // one comes back as a bad signature.)
                Err(rustls::Error::InvalidCertificate(
                    CertificateError::UnknownIssuer | CertificateError::BadSignature,
                )) => {}
                Err(e) => signed_err = Some(e),
            }
        }
        if let Some(a) = &self.authorities {
            return a.verify_server_cert(end_entity, intermediates, name, ocsp, now);
        }
        Err(signed_err.unwrap_or_else(|| self.refusal.clone()))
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
            &self.provider.signature_verification_algorithms,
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
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// The TLS crypto provider every IDN connection and client uses: ring, with
/// ChaCha20-Poly1305 first on CPUs without AES instructions (x86-64 and 64-bit ARM have
/// them). Made once.
pub fn crypto_provider() -> Arc<CryptoProvider> {
    static P: std::sync::OnceLock<Arc<CryptoProvider>> = std::sync::OnceLock::new();
    P.get_or_init(|| {
        // ring by choice (pure Rust and C, no CMake or NASM at the build): rustls marks it
        // deprecated for having no post-quantum key exchange, which IDN doesn't use.
        #[allow(deprecated)]
        let mut p = rustls::crypto::ring::default_provider();
        if !cfg!(any(target_arch = "x86_64", target_arch = "aarch64")) {
            p.cipher_suites
                .sort_by_key(|s| s.suite() != rustls::CipherSuite::TLS13_CHACHA20_POLY1305_SHA256);
        }
        Arc::new(p)
    })
    .clone()
}

/// The signature checks of a certificate verifier that takes Ed25519 over TLS 1.3 only
/// (every IDN connection's): TLS 1.2 refused, TLS 1.3 checked with the algorithms at
/// `self.FIELD` (`idn_pin::ed25519_tls13_signatures!(algs)` inside the `impl`). One copy
/// of the three methods for every verifier.
#[macro_export]
macro_rules! ed25519_tls13_signatures {
    ($($algs:ident).+) => {
        fn verify_tls12_signature(
            &self,
            _: &[u8],
            _: &::rustls::pki_types::CertificateDer<'_>,
            _: &::rustls::DigitallySignedStruct,
        ) -> Result<::rustls::client::danger::HandshakeSignatureValid, ::rustls::Error> {
            Err(::rustls::Error::General("TLS 1.2 is not used".into()))
        }
        fn verify_tls13_signature(
            &self,
            m: &[u8],
            c: &::rustls::pki_types::CertificateDer<'_>,
            d: &::rustls::DigitallySignedStruct,
        ) -> Result<::rustls::client::danger::HandshakeSignatureValid, ::rustls::Error> {
            ::rustls::crypto::verify_tls13_signature(m, c, d, &self.$($algs).+)
        }
        fn supported_verify_schemes(&self) -> Vec<::rustls::SignatureScheme> {
            vec![::rustls::SignatureScheme::ED25519]
        }
    };
}

/// Any server certificate taken (a plant device's self-signed one, a probe that only
/// wants an answer): the connection is encrypted, not authenticated. The handshake's
/// signatures are still checked, TLS 1.2 and 1.3, with the provider's algorithms.
#[derive(Debug)]
pub struct AnyCert(pub Arc<CryptoProvider>);

impl ServerCertVerifier for AnyCert {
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
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(m, c, d, &self.0.signature_verification_algorithms)
    }
    fn verify_tls13_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(m, c, d, &self.0.signature_verification_algorithms)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider() -> Arc<CryptoProvider> {
        crypto_provider()
    }

    fn check(pin: &Pin, der: &[u8], name: &str) -> Result<(), rustls::Error> {
        let name = ServerName::try_from(name.to_owned()).unwrap();
        pin.verify_server_cert(
            &CertificateDer::from(der.to_vec()),
            &[],
            &name,
            &[],
            UnixTime::now(),
        )
        .map(|_| ())
    }

    fn self_signed(name: &str) -> Vec<u8> {
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        rcgen::CertificateParams::new(vec![name.to_owned()])
            .unwrap()
            .self_signed(&key)
            .unwrap()
            .der()
            .to_vec()
    }

    #[test]
    fn fingerprints_parse_strictly() {
        let hex = "ab".repeat(32);
        assert_eq!(parse_fingerprint(&hex), Some([0xab; 32]));
        assert_eq!(parse_fingerprint(&hex.to_uppercase()), Some([0xab; 32]));
        let colons = vec!["ab"; 32].join(":");
        assert_eq!(parse_fingerprint(&colons), Some([0xab; 32]));
        let spaced = vec!["AB"; 32].join(" ");
        assert_eq!(parse_fingerprint(&format!(" {spaced} ")), Some([0xab; 32]));
        assert_eq!(parse_fingerprint(&format!("{hex}a")), None);
        assert_eq!(parse_fingerprint(&hex[1..]), None);
        assert_eq!(parse_fingerprint(&format!("{}zz", &hex[2..])), None);
        assert_eq!(
            parse_fingerprint(&format!("{}-{}", &hex[..32], &hex[32..])),
            None
        );
        assert_eq!(parse_fingerprint(&format!("+{}", &hex[1..])), None);
        assert_eq!(parse_fingerprint(""), None);
    }

    #[test]
    fn the_pin_decides() {
        let der = self_signed("desk.local");
        let other = self_signed("desk.local");
        // By fingerprint, whatever the name.
        let by_fp = Pin::new(provider()).sha256(CertFingerprint::of(&der));
        assert!(check(&by_fp, &der, "192.168.1.5").is_ok());
        assert_eq!(
            check(&by_fp, &other, "192.168.1.5"),
            Err(rustls::Error::InvalidCertificate(
                CertificateError::UnknownIssuer
            ))
        );
        // The certificate itself (not a CA: equality alone).
        let by_cert = Pin::new(provider()).certificate(der.clone());
        assert!(check(&by_cert, &der, "10.0.0.1").is_ok());
        assert!(check(&by_cert, &other, "10.0.0.1").is_err());
        // A certificate it didn't sign gets the refusal's error, not webpki's.
        let changed = Pin::new(provider())
            .certificate(der.clone())
            .refusal(rustls::Error::General("enrol again".into()));
        assert_eq!(
            check(&changed, &other, "10.0.0.1"),
            Err(rustls::Error::General("enrol again".into()))
        );
        // Its own refusal when nothing else is trusted.
        let refuse = Pin::new(provider())
            .sha256(CertFingerprint::from_bytes([0; 32]))
            .refusal(rustls::Error::General("enrol again".into()));
        assert_eq!(
            check(&refuse, &der, "x"),
            Err(rustls::Error::General("enrol again".into()))
        );
        // Public authorities don't vouch for a self-signed certificate.
        let roots = RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        };
        let public = Pin::new(provider()).public_authorities(roots).unwrap();
        assert!(check(&public, &der, "desk.local").is_err());
    }

    /// A site CA, as the site makes it, and its issuer.
    fn site_ca() -> (Vec<u8>, rcgen::Issuer<'static, rcgen::KeyPair>) {
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
        let mut ca = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        ca.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Constrained(0));
        let der = ca.self_signed(&key).unwrap().der().to_vec();
        (der, rcgen::Issuer::new(ca, key))
    }

    fn uri(u: &str) -> rcgen::SanType {
        rcgen::SanType::URI(rcgen::string::Ia5String::try_from(u.to_owned()).unwrap())
    }

    /// A certificate for a machine's HTTPS ports, shaped as the site issues it: DNS and IP
    /// names, `urn:idn:lan:<fingerprint>`, server authentication only, a week's life.
    fn lan_params() -> rcgen::CertificateParams {
        let mut p = rcgen::CertificateParams::new(vec!["desk.site".to_owned()]).unwrap();
        p.subject_alt_names
            .push(rcgen::SanType::IpAddress([192, 168, 1, 9].into()));
        p.subject_alt_names
            .push(uri(&format!("urn:idn:lan:{}", "ab".repeat(32))));
        p.key_usages = vec![rcgen::KeyUsagePurpose::DigitalSignature];
        p.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
        p
    }

    #[test]
    fn a_pinned_ca_vouches_for_its_lan_certificates_whatever_the_name() {
        let (ca, issuer) = site_ca();
        let leaf_key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
        let leaf = lan_params().signed_by(&leaf_key, &issuer).unwrap();
        let pin = Pin::new(provider()).certificate(ca.clone());
        assert!(check(&pin, leaf.der(), "desk.site").is_ok());
        assert!(
            check(&pin, leaf.der(), "10.1.2.3").is_ok(),
            "name not checked"
        );
        assert!(check(&pin, &self_signed("desk.site"), "desk.site").is_err());
        // Signed by it but expired: refused, with the CA path's own reason.
        let mut old = lan_params();
        old.not_before = rcgen::date_time_ymd(2000, 1, 1);
        old.not_after = rcgen::date_time_ymd(2001, 1, 1);
        let expired = old.signed_by(&leaf_key, &issuer).unwrap();
        assert!(matches!(
            check(&pin, expired.der(), "desk.site"),
            Err(rustls::Error::InvalidCertificate(CertificateError::Expired))
                | Err(rustls::Error::InvalidCertificate(
                    CertificateError::ExpiredContext { .. }
                ))
        ));
        // Another CA's LAN certificate: not signed by the pinned one.
        let (_, other) = site_ca();
        let foreign = lan_params().signed_by(&leaf_key, &other).unwrap();
        assert_eq!(
            check(&pin, foreign.der(), "desk.site"),
            Err(rustls::Error::InvalidCertificate(
                CertificateError::UnknownIssuer
            ))
        );
        // With a refusal of its own: that, not webpki's error, whether webpki found the
        // issuer by name (a bad signature) or not at all (an unknown issuer). The default
        // refusal is webpki's UnknownIssuer too, so only this shows the swap.
        let refusal = rustls::Error::General("enrol again".into());
        let mine = Pin::new(provider())
            .certificate(ca)
            .refusal(refusal.clone());
        assert_eq!(
            check(&mine, foreign.der(), "desk.site"),
            Err(refusal.clone())
        );
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
        let mut named = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        named.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Constrained(0));
        named
            .distinguished_name
            .push(rcgen::DnType::CommonName, "Another site");
        let named = rcgen::Issuer::new(named, key);
        let unknown = lan_params().signed_by(&leaf_key, &named).unwrap();
        assert_eq!(check(&mine, unknown.der(), "desk.site"), Err(refusal));
    }

    /// Two machines of one site, their certificates with the same names: only the one asked
    /// for is taken, and another CA's certificate that claims its fingerprint isn't.
    #[test]
    fn a_pinned_machine_is_told_from_the_sites_others() {
        let (ca, issuer) = site_ca();
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
        let lan = |fp: &str, by: &rcgen::Issuer<'static, rcgen::KeyPair>| {
            let mut p = lan_params();
            p.subject_alt_names.pop();
            p.subject_alt_names.push(uri(&format!("urn:idn:lan:{fp}")));
            p.signed_by(&key, by).unwrap().der().to_vec()
        };
        let (desk, other) = (
            lan(&"ab".repeat(32), &issuer),
            lan(&"cd".repeat(32), &issuer),
        );
        let any = Pin::new(provider()).certificate(ca.clone());
        assert!(check(&any, &desk, "desk.site").is_ok());
        assert!(check(&any, &other, "desk.site").is_ok());
        let machine = KeyFingerprint::from_bytes([0xab; 32]);
        let pin = Pin::new(provider()).certificate(ca).machine(machine);
        assert!(check(&pin, &desk, "desk.site").is_ok());
        assert!(check(&pin, &desk, "10.1.2.3").is_ok(), "name not checked");
        assert!(check(&pin, &other, "desk.site").is_err());
        assert!(check(&pin, &lan("ab", &issuer), "desk.site").is_err());
        let foreign = lan(&"ab".repeat(32), &site_ca().1);
        assert!(check(&pin, &foreign, "desk.site").is_err());
    }

    /// The two fingerprints of one certificate: each written its own way, each taken only
    /// where it belongs.
    #[test]
    fn a_certificates_fingerprint_is_not_its_keys() {
        let (ca, issuer) = site_ca();
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
        // The SubjectPublicKeyInfo of an Ed25519 key: a fixed start, then the key.
        let mut spki = vec![
            0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
        ];
        spki.extend(key.public_key_raw());
        let of_key = KeyFingerprint::of_spki(&spki);
        let mut p = lan_params();
        p.subject_alt_names.pop();
        p.subject_alt_names
            .push(uri(&format!("urn:idn:lan:{of_key}")));
        let der = p.signed_by(&key, &issuer).unwrap().der().to_vec();
        let of_cert = CertFingerprint::of(&der);
        assert_ne!(of_key.as_bytes(), of_cert.as_bytes());
        assert_eq!(KeyFingerprint::parse(&of_key.to_string()), Some(of_key));
        assert_eq!(CertFingerprint::parse(&of_cert.to_string()), Some(of_cert));
        assert_eq!(of_key.to_string().len(), 64);
        assert_eq!(of_cert.to_string().len(), 95);
        // Each pin with its own kind, and with the other's bytes.
        let by_cert = |fp| check(&Pin::new(provider()).sha256(fp), &der, "x").is_ok();
        assert!(by_cert(of_cert));
        assert!(!by_cert(CertFingerprint::from_bytes(*of_key.as_bytes())));
        let by_machine = |fp| {
            let pin = Pin::new(provider()).certificate(ca.clone()).machine(fp);
            check(&pin, &der, "x").is_ok()
        };
        assert!(by_machine(of_key));
        assert!(!by_machine(KeyFingerprint::from_bytes(*of_cert.as_bytes())));
    }

    #[test]
    fn a_pinned_ca_refuses_what_else_it_signed() {
        let (ca, issuer) = site_ca();
        let refusal = rustls::Error::General("enrol again".into());
        let pin = Pin::new(provider())
            .certificate(ca)
            .refusal(refusal.clone());
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
        // A device certificate, as the site issues it: URIs only, both authentications,
        // until 9999.
        let mut device = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        device.subject_alt_names = vec![
            uri(&format!("urn:idn:fp:{}", "ab".repeat(32))),
            uri("urn:idn:kind:app"),
        ];
        device.not_after = rcgen::date_time_ymd(9999, 12, 31);
        device.key_usages = vec![rcgen::KeyUsagePurpose::DigitalSignature];
        device.extended_key_usages = vec![
            rcgen::ExtendedKeyUsagePurpose::ClientAuth,
            rcgen::ExtendedKeyUsagePurpose::ServerAuth,
        ];
        let device = device.signed_by(&key, &issuer).unwrap();
        assert_eq!(check(&pin, device.der(), "10.1.2.3"), Err(refusal.clone()));
        // A plain server certificate with a DNS name, no marker.
        let plain = rcgen::CertificateParams::new(vec!["desk.site".to_owned()])
            .unwrap()
            .signed_by(&key, &issuer)
            .unwrap();
        assert_eq!(check(&pin, plain.der(), "desk.site"), Err(refusal.clone()));
        // The marker with nothing after it, or as a DNS name, isn't the marker.
        let mut bare = lan_params();
        bare.subject_alt_names = vec![uri("urn:idn:lan:")];
        let bare = bare.signed_by(&key, &issuer).unwrap();
        assert_eq!(check(&pin, bare.der(), "desk.site"), Err(refusal.clone()));
        let mut dns = lan_params();
        dns.subject_alt_names = vec![rcgen::SanType::DnsName(
            rcgen::string::Ia5String::try_from("urn-idn-lan.site".to_owned()).unwrap(),
        )];
        let dns = dns.signed_by(&key, &issuer).unwrap();
        assert_eq!(check(&pin, dns.der(), "urn-idn-lan.site"), Err(refusal));
    }

    /// The chain alone: a certificate these roots signed is taken under any name, another
    /// authority's under none, nor an expired one.
    #[test]
    fn a_chain_is_checked_without_the_name() {
        let (ca, issuer) = site_ca();
        let mut roots = RootCertStore::empty();
        roots.add(CertificateDer::from(ca)).unwrap();
        let v = WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider())
            .build()
            .unwrap();
        let v = ChainOnly(v);
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
        let check = |by: &rcgen::Issuer<'static, rcgen::KeyPair>, ended: bool| {
            let mut p = lan_params();
            if ended {
                p.not_before = rcgen::date_time_ymd(2000, 1, 1);
                p.not_after = rcgen::date_time_ymd(2001, 1, 1);
            }
            let der = p.signed_by(&key, by).unwrap().der().to_vec();
            let name = ServerName::try_from("another.name").unwrap();
            v.verify_server_cert(&CertificateDer::from(der), &[], &name, &[], UnixTime::now())
                .is_ok()
        };
        assert!(check(&issuer, false));
        assert!(!check(&issuer, true));
        assert!(!check(&site_ca().1, false));
    }

    #[test]
    fn a_certificates_signature_algorithm_is_read() {
        // id-Ed25519, 1.3.101.112.
        let (ca, _) = site_ca();
        assert_eq!(signature_algorithm(&ca), Some(&[0x2b, 0x65, 0x70][..]));
        // ecdsa-with-SHA256.
        assert_eq!(
            signature_algorithm(&self_signed("desk.local")),
            Some(&[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02][..])
        );
        assert_eq!(signature_algorithm(&[1, 2, 3]), None);
        assert_eq!(signature_algorithm(&[]), None);
    }

    #[test]
    fn the_lan_marker_is_read_safely() {
        fn is_lan_certificate(der: &[u8]) -> bool {
            lan_machine(der).is_some()
        }
        let (_, issuer) = site_ca();
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
        let mut critical = lan_params();
        critical.distinguished_name = rcgen::DistinguishedName::new();
        let lan = lan_params()
            .signed_by(&key, &issuer)
            .unwrap()
            .der()
            .to_vec();
        assert_eq!(lan_machine(&lan), Some("ab".repeat(32).as_bytes()));
        assert!(!is_lan_certificate(&self_signed("desk.site")));
        // A SAN marked critical (no subject name) still reads.
        critical
            .subject_alt_names
            .retain(|n| matches!(n, rcgen::SanType::URI(_)));
        let critical = critical.signed_by(&key, &issuer).unwrap().der().to_vec();
        assert!(is_lan_certificate(&critical));
        // Cut short anywhere, or nothing like DER: false, never a panic.
        for n in 0..lan.len() {
            assert!(!is_lan_certificate(&lan[..n]), "cut at {n}");
        }
        assert!(!is_lan_certificate(&[]));
        assert!(!is_lan_certificate(&[0x30, 0x84, 0xff, 0xff, 0xff, 0xff]));
        assert!(!is_lan_certificate(&[
            0x30, 0x89, 1, 2, 3, 4, 5, 6, 7, 8, 9
        ]));
        assert!(!is_lan_certificate(&[0x1f, 0x00]));
        assert!(!is_lan_certificate(&[0xff; 64]));
    }
}
