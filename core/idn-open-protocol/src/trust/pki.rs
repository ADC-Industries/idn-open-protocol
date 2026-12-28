//! Keys, certificates and revocation lists for site trust (§E.10.1, §E.10.5, §E.10.6).
//!
//! Everything is Ed25519. Certificates are issued with rcgen and checked with
//! x509-parser; TLS handshake signatures are checked by rustls, as for `secure/1`.

use idn_common::err::other as err;
use idn_common::sync::RwLockOk as _;
pub use idn_pin::{CertFingerprint, KeyFingerprint};
use rustls::client::danger::{ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, WebPkiSupportedAlgorithms};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{DistinguishedName, SignatureScheme};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;
use std::sync::{Arc, RwLock};

/// What a handshake's error starts with when the IDN Node refused to sign for it.
pub(crate) const NODE_SIGNING: &str = "signing by the IDN Node";

/// DER prefix of an Ed25519 SubjectPublicKeyInfo; the 32-byte key follows.
const SPKI_PREFIX: [u8; 12] = [
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];

/// The DER SubjectPublicKeyInfo of an Ed25519 public key.
pub fn spki(public: &[u8; 32]) -> Vec<u8> {
    let mut v = SPKI_PREFIX.to_vec();
    v.extend_from_slice(public);
    v
}

/// The Ed25519 public key in a DER SubjectPublicKeyInfo.
pub fn public_from_spki(spki: &[u8]) -> Option<[u8; 32]> {
    spki.strip_prefix(&SPKI_PREFIX[..])?.try_into().ok()
}

/// The fingerprint of a key (§E.10.1): SHA-256 of the DER SubjectPublicKeyInfo, 64 lower-case
/// hex digits. A device's, a machine's and a site CA's fingerprint are this kind, never the
/// SHA-256 of a whole certificate ([`CertFingerprint`], what clients pin of a server's).
pub fn key_fingerprint(spki: &[u8]) -> String {
    KeyFingerprint::of_spki(spki).to_string()
}

/// The [`key_fingerprint`] of the Ed25519 key in the certificate `der`; `None` for any other
/// key, or bytes that aren't a certificate alone.
pub fn key_fingerprint_in(der: &[u8]) -> Option<String> {
    crate::secure::ed25519_public_key(der).map(|k| key_fingerprint(&spki(&k)))
}

/// Signs with a key held by another process: the IDN Node (spec/extensions/idn-node.md
/// §N.4.4). `key` names which of its keys: `device`, `site` (the passphrase key) or
/// `link`.
pub trait RemoteSigner: Send + Sync + std::fmt::Debug {
    /// The Ed25519 signature of `message` (a TLS 1.3 `CertificateVerify` input).
    fn sign(&self, key: &str, message: &[u8]) -> io::Result<Vec<u8>>;
}

/// Where a key's secret half is.
#[derive(Clone)]
enum Secret {
    /// Here, as PKCS#8.
    Local(Vec<u8>),
    /// In another process, which signs on request.
    Remote(Arc<dyn RemoteSigner>, &'static str),
}

/// An Ed25519 key pair kept as PKCS#8, or the public half of one held by the IDN Node.
#[derive(Clone)]
pub struct KeyFile {
    secret: Secret,
    /// The public key.
    pub public: [u8; 32],
}

impl std::fmt::Debug for KeyFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "KeyFile({})",
            &key_fingerprint(&spki(&self.public))[..16]
        ) // never the secret
    }
}

impl KeyFile {
    /// A new random key pair.
    pub fn generate() -> io::Result<Self> {
        let pkcs8 =
            ring::signature::Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new())
                .map_err(err)?;
        Self::from_pkcs8(pkcs8.as_ref().to_vec())
    }

    pub(crate) fn from_pkcs8(pkcs8: Vec<u8>) -> io::Result<Self> {
        use ring::signature::KeyPair;
        let kp =
            ring::signature::Ed25519KeyPair::from_pkcs8_maybe_unchecked(&pkcs8).map_err(err)?;
        let public = kp.public_key().as_ref().try_into().map_err(err)?;
        Ok(KeyFile {
            secret: Secret::Local(pkcs8),
            public,
        })
    }

    /// The public half of a key held by another process, which signs for it.
    pub(crate) fn remote(
        public: [u8; 32],
        signer: Arc<dyn RemoteSigner>,
        which: &'static str,
    ) -> Self {
        KeyFile {
            secret: Secret::Remote(signer, which),
            public,
        }
    }

    /// Whether the secret half is in this process.
    pub fn is_local(&self) -> bool {
        matches!(self.secret, Secret::Local(_))
    }

    /// The Ed25519 signature of `message`, made here or by the key's holder.
    pub fn sign(&self, message: &[u8]) -> io::Result<Vec<u8>> {
        match &self.secret {
            Secret::Local(pkcs8) => {
                let kp = ring::signature::Ed25519KeyPair::from_pkcs8_maybe_unchecked(pkcs8)
                    .map_err(err)?;
                Ok(kp.sign(message).as_ref().to_vec())
            }
            Secret::Remote(s, which) => s.sign(which, message),
        }
    }

    /// The key for rustls's handshakes.
    pub(crate) fn signing_key(
        &self,
        provider: &CryptoProvider,
    ) -> io::Result<Arc<dyn rustls::sign::SigningKey>> {
        match &self.secret {
            Secret::Local(pkcs8) => provider
                .key_provider
                .load_private_key(PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
                    pkcs8.clone(),
                )))
                .map_err(err),
            Secret::Remote(..) => Ok(Arc::new(RemoteKey(self.clone()))),
        }
    }

    /// A certificate chain with this key, for a TLS configuration's resolver.
    pub fn certified(
        &self,
        chain: Vec<CertificateDer<'static>>,
        provider: &CryptoProvider,
    ) -> io::Result<Arc<rustls::sign::SingleCertAndKey>> {
        let ck = rustls::sign::CertifiedKey::new(chain, self.signing_key(provider)?);
        Ok(Arc::new(rustls::sign::SingleCertAndKey::from(ck)))
    }

    /// Loads the key at `path`, or creates it there (readable by this user only). One that
    /// other accounts may read is made private again; one that can't be, or that another
    /// account owns, is used with a warning in the log
    /// ([`idn_common::fsutil::read_private`]).
    pub fn load_or_create(path: &Path) -> io::Result<Self> {
        match idn_common::fsutil::read_private(path) {
            Ok(b) => Self::from_pkcs8(b),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let k = Self::generate()?;
                idn_common::fsutil::write_private(path, k.pkcs8())?;
                Ok(k)
            }
            Err(e) => Err(e),
        }
    }

    /// The SubjectPublicKeyInfo.
    pub fn spki(&self) -> Vec<u8> {
        spki(&self.public)
    }

    /// The fingerprint.
    pub fn fingerprint(&self) -> String {
        key_fingerprint(&self.spki())
    }

    /// For issuing or self-signing certificates: only a key held here can.
    pub(crate) fn rcgen(&self) -> io::Result<rcgen::KeyPair> {
        match &self.secret {
            Secret::Local(pkcs8) => rcgen::KeyPair::try_from(pkcs8.as_slice()).map_err(err),
            Secret::Remote(..) => Err(err("this key is held by the IDN Node")),
        }
    }

    /// The PKCS#8 bytes (for a CA backup); empty for a key held by the IDN Node.
    pub fn pkcs8(&self) -> &[u8] {
        match &self.secret {
            Secret::Local(pkcs8) => pkcs8,
            Secret::Remote(..) => &[],
        }
    }
}

/// A key held by another process, as rustls's signing key: Ed25519 only.
#[derive(Debug)]
struct RemoteKey(KeyFile);

impl rustls::sign::SigningKey for RemoteKey {
    fn choose_scheme(&self, offered: &[SignatureScheme]) -> Option<Box<dyn rustls::sign::Signer>> {
        offered
            .contains(&SignatureScheme::ED25519)
            .then(|| Box::new(RemoteSign(self.0.clone())) as Box<dyn rustls::sign::Signer>)
    }

    fn algorithm(&self) -> rustls::SignatureAlgorithm {
        rustls::SignatureAlgorithm::ED25519
    }
}

#[derive(Debug)]
struct RemoteSign(KeyFile);

impl rustls::sign::Signer for RemoteSign {
    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, rustls::Error> {
        self.0
            .sign(message)
            .map_err(|e| rustls::Error::General(format!("{NODE_SIGNING}: {e}")))
    }

    fn scheme(&self) -> SignatureScheme {
        SignatureScheme::ED25519
    }
}

/// Whether `n` may be a DNS name in a certificate: letters, digits, `-` and `.` in
/// labels of 1–63, at most 253 in all, no wildcards.
#[doc(hidden)]
pub fn dns_name_ok(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 253
        && n.split('.').all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

/// `der` as PEM with this label (`CERTIFICATE`): base64 in lines of 64.
pub fn pem(label: &str, der: &[u8]) -> String {
    let b = idn_common::text::base64(der);
    let mut out = format!("-----BEGIN {label}-----\n");
    for line in b.as_bytes().chunks(64) {
        out.push_str(std::str::from_utf8(line).unwrap_or(""));
        out.push('\n');
    }
    out.push_str(&format!("-----END {label}-----\n"));
    out
}

/// An Ed25519 public key for rcgen to put in a certificate.
struct RawKey([u8; 32]);

impl rcgen::PublicKeyData for RawKey {
    fn der_bytes(&self) -> &[u8] {
        &self.0
    }
    fn algorithm(&self) -> &'static rcgen::SignatureAlgorithm {
        &rcgen::PKCS_ED25519
    }
}

/// What a device certificate says (§E.10.5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CertInfo {
    /// Serial number bytes, as encoded.
    pub serial: Vec<u8>,
    /// The device fingerprint (from `urn:idn:fp:`, checked against the key).
    pub fingerprint: String,
    /// CN.
    pub name: String,
    /// `output`, `input`, `app` or `authority`.
    pub kind: String,
    /// Unix seconds it was issued at (`notBefore`); 0: not known.
    pub issued: i64,
}

/// What a certificate the site CA issues is for: all that differs between the two kinds.
enum Purpose<'a> {
    /// A device's for `secure/2` (§E.10.5): of this kind, valid from `from` until 9999, for
    /// both ends of a connection.
    Device {
        kind: &'a str,
        from: time::OffsetDateTime,
    },
    /// A machine's for its HTTPS ports (§E.10.11): under these names and addresses, valid
    /// from an hour ago (clocks differ) for [`LAN_CERT_LIFE`], for servers only.
    Https {
        names: &'a [String],
        ips: &'a [std::net::IpAddr],
    },
}

/// The SubjectPublicKeyInfo (DER) of the certificate `der`: the one place a certificate's key
/// is read. With `whole`, bytes after the certificate make it no certificate; without, they
/// are passed over.
pub fn certificate_spki(der: &[u8], whole: bool) -> io::Result<Vec<u8>> {
    let (rest, c) = x509_parser::parse_x509_certificate(der).map_err(err)?;
    if whole && !rest.is_empty() {
        return Err(err("bytes after the certificate"));
    }
    Ok(c.public_key().raw.to_vec())
}

/// The site certificate authority, inside the Discovery Server (§E.10.1).
pub struct Ca {
    key: KeyFile,
    kp: rcgen::KeyPair,
    cert: rcgen::Certificate,
}

fn ca_params() -> io::Result<rcgen::CertificateParams> {
    let mut p = rcgen::CertificateParams::new(Vec::<String>::new()).map_err(err)?;
    p.distinguished_name = rcgen::DistinguishedName::new();
    p.distinguished_name
        .push(rcgen::DnType::CommonName, "IDN site authority");
    p.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Constrained(0));
    p.key_usages = vec![
        rcgen::KeyUsagePurpose::KeyCertSign,
        rcgen::KeyUsagePurpose::CrlSign,
        rcgen::KeyUsagePurpose::DigitalSignature,
    ];
    // Fixed serial and validity: the same key always gives the same certificate.
    p.serial_number = Some(rcgen::SerialNumber::from(1u64));
    p.not_before = rcgen::date_time_ymd(2000, 1, 1);
    p.not_after = rcgen::date_time_ymd(9999, 12, 31);
    Ok(p)
}

impl Ca {
    /// The CA with this key (its certificate is rebuilt identically each time).
    pub fn from_key(key: KeyFile) -> io::Result<Self> {
        let kp = key.rcgen()?;
        let cert = ca_params()?.self_signed(&kp).map_err(err)?;
        Ok(Ca { key, kp, cert })
    }

    /// What signs as the CA: its name, key identifier and key usages, and its key.
    fn issuer(&self) -> io::Result<rcgen::Issuer<'static, &rcgen::KeyPair>> {
        Ok(rcgen::Issuer::new(ca_params()?, &self.kp))
    }

    /// The CA certificate (DER). (rcgen 0.14 writes its key usage as DER has it, `03 02
    /// 01 86`; 0.13 wrote `03 03 07 86 00`: the bytes differ from a site's earlier ones,
    /// its key, name and every fingerprint (all from the key) don't.)
    pub fn cert_der(&self) -> Vec<u8> {
        self.cert.der().to_vec()
    }

    /// The CA key, for backups.
    pub fn key(&self) -> &KeyFile {
        &self.key
    }

    /// The CA fingerprint (§E.10.1).
    pub fn fingerprint(&self) -> String {
        self.key.fingerprint()
    }

    /// Issues a device certificate (§E.10.5): random 128-bit serial, CN = name, SAN URIs
    /// for fingerprint and kind, valid from now until 9999.
    pub fn issue(
        &self,
        device_spki: &[u8],
        name: &str,
        kind: &str,
    ) -> io::Result<(Vec<u8>, CertInfo)> {
        self.issue_after(device_spki, name, kind, None)
    }

    /// [`issue`](Self::issue) for a machine the site's revocation list names since `after`
    /// (Unix seconds) and that is let in again: the certificate says it was issued later
    /// than that, so the list doesn't refuse it ([`Crl::revokes`]).
    pub fn issue_after(
        &self,
        device_spki: &[u8],
        name: &str,
        kind: &str,
        after: Option<i64>,
    ) -> io::Result<(Vec<u8>, CertInfo)> {
        let now = time::OffsetDateTime::now_utc();
        let from = after
            .and_then(|t| time::OffsetDateTime::from_unix_timestamp(t.saturating_add(1)).ok())
            .map_or(now, |t| t.max(now));
        let (der, serial, fp) = self.signed(device_spki, name, Purpose::Device { kind, from })?;
        let info = CertInfo {
            serial: serial.to_vec(),
            fingerprint: fp,
            name: name.to_owned(),
            kind: kind.to_owned(),
            issued: from.unix_timestamp(),
        };
        Ok((der, info))
    }

    /// Issues a machine's certificate for its HTTPS ports (§E.10.11): the device key
    /// `device_spki`, CN = name, DNS and IP SubjectAltNames for `names` and `ips` and
    /// `urn:idn:lan:<fingerprint>`, server authentication only, valid from an hour ago
    /// (clocks differ) for [`LAN_CERT_LIFE`]. It has no `urn:idn:fp:`, so `secure/2`
    /// never takes it as a device certificate ([`Anchor::verify`]).
    pub fn issue_lan(
        &self,
        device_spki: &[u8],
        name: &str,
        names: &[String],
        ips: &[std::net::IpAddr],
    ) -> io::Result<Vec<u8>> {
        self.signed(device_spki, name, Purpose::Https { names, ips })
            .map(|(der, _, _)| der)
    }

    /// The one way a certificate is issued: for the Ed25519 key `device_spki`, CN = `name`,
    /// a random 128-bit serial, and what `purpose` says of its names, dates and uses. Gives
    /// the certificate (DER), its serial and the key's fingerprint.
    fn signed(
        &self,
        device_spki: &[u8],
        name: &str,
        purpose: Purpose<'_>,
    ) -> io::Result<(Vec<u8>, [u8; 16], String)> {
        let public = public_from_spki(device_spki).ok_or_else(|| err("not an Ed25519 key"))?;
        let fp = key_fingerprint(device_spki);
        let mut serial = crate::random::secure_random::<16>();
        serial[0] &= 0x7f; // positive INTEGER
        serial[0] |= 0x01; // and no leading zero byte to strip
        let text = |s: String| rcgen::string::Ia5String::try_from(s).map_err(err);
        let now = time::OffsetDateTime::now_utc();
        let mut p = rcgen::CertificateParams::new(Vec::<String>::new()).map_err(err)?;
        match purpose {
            Purpose::Device { kind, from } => {
                p.subject_alt_names = vec![
                    rcgen::SanType::URI(text(format!("urn:idn:fp:{fp}"))?),
                    rcgen::SanType::URI(text(format!("urn:idn:kind:{kind}"))?),
                ];
                p.not_before = from;
                p.not_after = rcgen::date_time_ymd(9999, 12, 31) + time::Duration::seconds(86_399);
                p.extended_key_usages = vec![
                    rcgen::ExtendedKeyUsagePurpose::ClientAuth,
                    rcgen::ExtendedKeyUsagePurpose::ServerAuth,
                ];
            }
            Purpose::Https { names, ips } => {
                let mut sans = Vec::new();
                for n in names {
                    sans.push(rcgen::SanType::DnsName(text(n.clone())?));
                }
                sans.extend(ips.iter().map(|ip| rcgen::SanType::IpAddress(*ip)));
                sans.push(rcgen::SanType::URI(text(format!("{LAN_URN}{fp}"))?));
                p.subject_alt_names = sans;
                p.not_before = now - time::Duration::hours(1);
                p.not_after = now + time::Duration::seconds(LAN_CERT_LIFE.as_secs() as i64);
                p.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
            }
        }
        p.distinguished_name = rcgen::DistinguishedName::new();
        p.distinguished_name.push(rcgen::DnType::CommonName, name);
        p.serial_number = Some(rcgen::SerialNumber::from_slice(&serial));
        p.key_usages = vec![rcgen::KeyUsagePurpose::DigitalSignature];
        p.use_authority_key_identifier_extension = true;
        let cert = p.signed_by(&RawKey(public), &self.issuer()?).map_err(err)?;
        Ok((cert.der().to_vec(), serial, fp))
    }

    /// A CRL (§E.10.6) with this number, listing these serials.
    pub fn crl(&self, number: u64, revoked: &[Vec<u8>]) -> io::Result<Vec<u8>> {
        self.crl_with(number, revoked, &BTreeMap::new())
    }

    /// A CRL (§E.10.6) with this number, listing these serials, and these machines by
    /// fingerprint with the time (Unix seconds) each was revoked at: every certificate of
    /// theirs issued until then is refused, its serial known here or not. Such an entry's
    /// serial is [`MACHINE_ENTRY`] and the fingerprint's 32 bytes, longer than any
    /// certificate's.
    pub fn crl_with(
        &self,
        number: u64,
        revoked: &[Vec<u8>],
        machines: &BTreeMap<String, i64>,
    ) -> io::Result<Vec<u8>> {
        let now = time::OffsetDateTime::now_utc();
        let entry = |serial: &[u8], at| rcgen::RevokedCertParams {
            serial_number: rcgen::SerialNumber::from_slice(serial),
            revocation_time: at,
            reason_code: None,
            invalidity_date: None,
        };
        let mut revoked_certs: Vec<_> = revoked.iter().map(|s| entry(s, now)).collect();
        for (fp, at) in machines {
            let fp = idn_common::hex::unhex(fp)
                .filter(|b| b.len() == 32)
                .ok_or_else(|| err("a revoked machine's fingerprint isn't 64 hex digits"))?;
            let at = time::OffsetDateTime::from_unix_timestamp(*at).map_err(err)?;
            revoked_certs.push(entry(&[&[MACHINE_ENTRY][..], &fp].concat(), at));
        }
        let p = rcgen::CertificateRevocationListParams {
            this_update: now,
            next_update: rcgen::date_time_ymd(9999, 12, 31),
            crl_number: rcgen::SerialNumber::from(number),
            issuing_distribution_point: None,
            revoked_certs,
            key_identifier_method: rcgen::KeyIdMethod::Sha256,
        };
        Ok(p.signed_by(&self.issuer()?).map_err(err)?.der().to_vec())
    }
}

/// How long a machine's certificate for its HTTPS ports lives (§E.10.11): renewed when
/// half of it is left, so a revoked machine's lapses within this time.
pub const LAN_CERT_LIFE: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 3600);

/// The SubjectAltName URI naming the machine (its fingerprint follows) in a certificate
/// for its HTTPS ports (§E.10.11).
pub const LAN_URN: &str = "urn:idn:lan:";

/// What a machine's certificate for its HTTPS ports says (§E.10.11).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanCert {
    /// The certificate (DER).
    pub der: Vec<u8>,
    /// Its DNS names.
    pub names: Vec<String>,
    /// Its IP addresses.
    pub ips: Vec<std::net::IpAddr>,
    /// Unix seconds it is valid until.
    pub not_after: i64,
}

impl LanCert {
    /// Whether it is valid now, and for at least `left` more.
    pub fn valid_for(&self, left: std::time::Duration) -> bool {
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        self.not_after > now.saturating_add(left.as_secs() as i64)
    }
}

/// The first byte of the serial of a CRL's entry that names a machine by its fingerprint
/// ([`Ca::crl_with`]).
const MACHINE_ENTRY: u8 = 1;

/// The most CRLs taken from one offer of a machine ([`Anchor::read_crl`]): far more than a
/// site is ever restored, and the signatures of few enough to check.
const MAX_CRLS: usize = 256;

/// The revocations held, from every verified CRL that brought any (§E.10.6). They only
/// grow: a newer CRL that lacks some (the site restored from a backup) takes none back.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Crl {
    /// The newest one's `cRLNumber`; 0 = none received yet.
    pub number: u64,
    /// Revoked serial numbers.
    pub serials: BTreeSet<Vec<u8>>,
    /// Revoked machines by fingerprint: every certificate issued until this time (Unix
    /// seconds) is revoked.
    pub machines: BTreeMap<String, i64>,
    /// The CRLs it is made of as received (for keeping and handing on), empty if none: the
    /// newest, followed by each older one that lists what those before it don't.
    pub der: Vec<u8>,
    /// The same, read.
    lists: Vec<Arc<SignedCrl>>,
}

/// One CRL whose signature was checked.
#[derive(Debug, PartialEq, Eq)]
struct SignedCrl {
    number: u64,
    serials: BTreeSet<Vec<u8>>,
    machines: BTreeMap<String, i64>,
    der: Vec<u8>,
}

impl Crl {
    /// Whether the certificate `info` was read from is revoked: by its serial, or by its
    /// machine's fingerprint when it was issued before that was listed (one issued since is
    /// of a machine let in again).
    pub fn revokes(&self, info: &CertInfo) -> bool {
        self.serials.contains(&info.serial)
            || self
                .machines
                .get(&info.fingerprint)
                .is_some_and(|at| info.issued <= *at)
    }

    /// The CRLs held as messages of at most `most` bytes each carry them: in one where they
    /// fit, else each by itself (each came in a message of its own). One larger than that is
    /// left out.
    pub(crate) fn in_messages(&self, most: usize) -> Vec<&[u8]> {
        if self.der.is_empty() {
            return Vec::new();
        }
        if self.der.len() <= most && self.lists.len() <= MAX_CRLS {
            return vec![self.der.as_slice()];
        }
        self.lists
            .iter()
            .map(|l| l.der.as_slice())
            .filter(|der| der.len() <= most)
            .collect()
    }

    /// Whether everything `l` lists is in here.
    fn covers(&self, l: &SignedCrl) -> bool {
        l.serials.is_subset(&self.serials)
            && l.machines
                .iter()
                .all(|(fp, at)| self.machines.get(fp).is_some_and(|t| t >= at))
    }

    /// These and what `more` lists, whatever their numbers: only those CRLs are kept that
    /// are needed for it.
    fn with(&self, more: Vec<SignedCrl>) -> Crl {
        let mut all = self.lists.clone();
        all.extend(more.into_iter().map(Arc::new));
        // (Stable: of two with one number, the one held stays first.)
        all.sort_by_key(|l| std::cmp::Reverse(l.number));
        let mut out = Crl::default();
        for l in all {
            if !out.lists.is_empty() && out.covers(&l) {
                continue;
            }
            out.number = out.number.max(l.number);
            out.serials.extend(l.serials.iter().cloned());
            for (fp, at) in &l.machines {
                let t = out.machines.entry(fp.clone()).or_insert(*at);
                *t = (*t).max(*at);
            }
            out.der.extend_from_slice(&l.der);
            out.lists.push(l);
        }
        out
    }
}

/// The revocation lists `new` (empty: none) for the site CA `ca_der`, with what `held` (kept
/// from before; empty: nothing) lists beside it: what a file holding `held` is given in its
/// place. Of `held`, what can be read counts ([`Anchor::accept_kept`]). An error when `new`
/// isn't that CA's: `held` is then to stay as it is.
pub fn merged_crls(ca_der: &[u8], held: &[u8], new: &[u8]) -> io::Result<Vec<u8>> {
    let anchor = Anchor::new(ca_der.to_vec())?;
    let _ = anchor.accept_kept(held);
    if !new.is_empty() {
        anchor.accept_crl(new)?;
    }
    let der = anchor.crl.read_ok().der.clone();
    Ok(der)
}

/// The pinned site CA and the latest CRL: what a device trusts (§E.10.4, §E.10.6).
#[derive(Debug)]
pub struct Anchor {
    /// The CA certificate (DER).
    pub ca_der: Vec<u8>,
    /// Its fingerprint.
    pub ca_fp: String,
    /// The revocations held.
    pub crl: RwLock<Crl>,
    /// How many certificates' signatures this one has checked.
    #[cfg(test)]
    pub(crate) signatures: std::sync::atomic::AtomicUsize,
}

fn strip_zeros(b: &[u8]) -> &[u8] {
    let i = b
        .iter()
        .position(|&x| x != 0)
        .unwrap_or(b.len().saturating_sub(1));
    &b[i..]
}

impl Anchor {
    /// Trusts this CA certificate. Fails if it isn't an Ed25519 CA.
    pub fn new(ca_der: Vec<u8>) -> io::Result<Self> {
        let spki = certificate_spki(&ca_der, false)?;
        let ca_fp = key_fingerprint(&spki);
        public_from_spki(&spki).ok_or_else(|| err("site CA is not Ed25519"))?;
        Ok(Anchor {
            ca_der,
            ca_fp,
            crl: RwLock::new(Crl::default()),
            #[cfg(test)]
            signatures: Default::default(),
        })
    }

    /// The CA's SubjectPublicKeyInfo (DER).
    pub fn ca_der_spki(&self) -> io::Result<Vec<u8>> {
        certificate_spki(&self.ca_der, false)
    }

    /// The first 16 hex digits of the CA fingerprint: `x_idn_ca` (§E.10.7).
    pub fn ca_id(&self) -> &str {
        &self.ca_fp[..16]
    }

    /// Verifies a CRL from the CA, or several one after another ([`Crl::der`]). Returns
    /// all that is held now when they brought anything new (a newer one, or a revocation
    /// not held yet, whatever the number), after installing it. Nothing held is ever let
    /// go: a revocation missing from a newer CRL still holds.
    pub fn accept_crl(&self, der: &[u8]) -> io::Result<Option<Crl>> {
        // (No end to their number: a file with more than some limit was refused whole, and
        // every revocation in it forgotten. The message or file it came in has one.)
        Ok(self.install(self.read_crls(der, usize::MAX)?))
    }

    /// [`accept_crl`](Self::accept_crl) for lists this machine kept itself: of a damaged file
    /// the ones before the damage still count. With all that is held now when they brought
    /// anything new, and what was wrong.
    pub fn accept_kept(&self, der: &[u8]) -> (Option<Crl>, Option<io::Error>) {
        let mut lists = Vec::new();
        let bad = self.read_crls_into(der, usize::MAX, &mut lists).err();
        (self.install(lists), bad)
    }

    fn install(&self, lists: Vec<SignedCrl>) -> Option<Crl> {
        let mut cur = self.crl.write_ok();
        let now = cur.with(lists);
        if now.der == cur.der {
            return None;
        }
        *cur = now;
        Some(cur.clone())
    }

    /// What the CRLs in `der` list, each signature checked, without installing them (the
    /// authority looks at one a machine holds). More than 256 are refused.
    pub fn read_crl(&self, der: &[u8]) -> io::Result<Crl> {
        Ok(Crl::default().with(self.read_crls(der, MAX_CRLS)?))
    }

    /// The CRLs in `der`, one after another, each signature checked.
    fn read_crls(&self, der: &[u8], most: usize) -> io::Result<Vec<SignedCrl>> {
        let mut out = Vec::new();
        self.read_crls_into(der, most, &mut out)?;
        Ok(out)
    }

    /// [`read_crls`](Self::read_crls) into `out`, which holds those before the error.
    fn read_crls_into(&self, der: &[u8], most: usize, out: &mut Vec<SignedCrl>) -> io::Result<()> {
        let (_, ca) = x509_parser::parse_x509_certificate(&self.ca_der).map_err(err)?;
        let mut left = der;
        loop {
            if out.len() >= most {
                return Err(err("too many revocation lists in one"));
            }
            let (rest, crl) = x509_parser::parse_x509_crl(left).map_err(err)?;
            crl.verify_signature(ca.public_key())
                .map_err(|e| err(format!("CRL signature: {e}")))?;
            let number = crl
                .crl_number()
                .and_then(|n| u64::try_from(n.clone()).ok())
                .ok_or_else(|| err("CRL without cRLNumber"))?;
            let mut l = SignedCrl {
                number,
                serials: BTreeSet::new(),
                machines: BTreeMap::new(),
                der: left[..left.len() - rest.len()].to_vec(),
            };
            for r in crl.iter_revoked_certificates() {
                match strip_zeros(r.raw_serial()) {
                    [MACHINE_ENTRY, fp @ ..] if fp.len() == 32 => {
                        l.machines
                            .insert(idn_common::hex::hex(fp), r.revocation_date.timestamp());
                    }
                    serial => {
                        l.serials.insert(serial.to_vec());
                    }
                }
            }
            out.push(l);
            if rest.is_empty() {
                return Ok(());
            }
            left = rest;
        }
    }

    /// Checks a machine's certificate for its HTTPS ports (§E.10.11): signed by this CA,
    /// for `public` (the machine's device key), for server authentication, not expired.
    pub fn verify_lan(&self, cert_der: &[u8], public: &[u8; 32]) -> io::Result<LanCert> {
        self.verify_lan_by(cert_der, |c| {
            public_from_spki(c.public_key().raw).as_ref() == Some(public)
        })
    }

    /// As [`Anchor::verify_lan`], for the machine whose device fingerprint is `machine`
    /// (`DeviceHealth.fingerprint`, the IDN Node's): its key, and its `urn:idn:lan:` name
    /// (a device certificate for `secure/2` is not one for HTTPS).
    pub fn verify_lan_of(&self, cert_der: &[u8], machine: &str) -> io::Result<LanCert> {
        let machine = machine.trim().to_ascii_lowercase();
        self.verify_lan_by(cert_der, |c| {
            let urn = format!("{LAN_URN}{machine}");
            key_fingerprint(c.public_key().raw) == machine
                && c.subject_alternative_name()
                    .ok()
                    .flatten()
                    .is_some_and(|san| {
                        san.value.general_names.iter().any(|n| {
                            matches!(n, x509_parser::extensions::GeneralName::URI(u)
                            if u.eq_ignore_ascii_case(&urn))
                        })
                    })
        })
    }

    /// The one check of a certificate against this CA: signed by it, then whatever `more`
    /// asks of what the certificate says.
    fn issued<T>(
        &self,
        cert_der: &[u8],
        more: impl FnOnce(&x509_parser::certificate::X509Certificate<'_>) -> io::Result<T>,
    ) -> io::Result<T> {
        let (_, ca) = x509_parser::parse_x509_certificate(&self.ca_der).map_err(err)?;
        let (_, c) = x509_parser::parse_x509_certificate(cert_der).map_err(err)?;
        #[cfg(test)]
        self.signatures
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        c.verify_signature(Some(ca.public_key()))
            .map_err(|e| err(format!("not issued by the site CA: {e}")))?;
        more(&c)
    }

    fn verify_lan_by(
        &self,
        cert_der: &[u8],
        mine: impl FnOnce(&x509_parser::certificate::X509Certificate<'_>) -> bool,
    ) -> io::Result<LanCert> {
        self.issued(cert_der, |c| {
            if !mine(c) {
                return Err(err("not for this machine's key"));
            }
            if !c
                .extended_key_usage()
                .ok()
                .flatten()
                .is_some_and(|e| e.value.server_auth)
            {
                return Err(err("not for server authentication"));
            }
            let mut out = LanCert {
                der: cert_der.to_vec(),
                names: Vec::new(),
                ips: Vec::new(),
                not_after: c.validity().not_after.timestamp(),
            };
            if let Ok(Some(san)) = c.subject_alternative_name() {
                for n in &san.value.general_names {
                    match n {
                        x509_parser::extensions::GeneralName::DNSName(d) => {
                            out.names.push((*d).to_owned())
                        }
                        x509_parser::extensions::GeneralName::IPAddress(b) => {
                            if let Ok(v4) = <[u8; 4]>::try_from(*b) {
                                out.ips.push(std::net::IpAddr::from(v4));
                            } else if let Ok(v6) = <[u8; 16]>::try_from(*b) {
                                out.ips.push(std::net::IpAddr::from(v6));
                            }
                        }
                        _ => {}
                    }
                }
            }
            if !out.valid_for(std::time::Duration::ZERO) {
                return Err(err("expired"));
            }
            Ok(out)
        })
    }

    /// Checks a peer's certificate: signed by this CA, consistent fingerprint, not revoked.
    pub fn verify(&self, cert_der: &[u8]) -> io::Result<CertInfo> {
        self.verify_with(cert_der, true)
    }

    /// As [`Anchor::verify`]; without `check_crl`, revoked certificates pass (the
    /// authority uses this to tell a revoked device so, §E.10.6).
    pub fn verify_with(&self, cert_der: &[u8], check_crl: bool) -> io::Result<CertInfo> {
        self.issued(cert_der, |c| {
            let own_fp = key_fingerprint(c.public_key().raw);
            let mut info = CertInfo {
                serial: strip_zeros(c.raw_serial()).to_vec(),
                fingerprint: String::new(),
                name: c
                    .subject()
                    .iter_common_name()
                    .next()
                    .and_then(|n| n.as_str().ok())
                    .unwrap_or("")
                    .to_owned(),
                kind: String::new(),
                issued: c.validity().not_before.timestamp(),
            };
            if let Ok(Some(san)) = c.subject_alternative_name() {
                for n in &san.value.general_names {
                    if let x509_parser::extensions::GeneralName::URI(u) = n {
                        if let Some(fp) = u.strip_prefix("urn:idn:fp:") {
                            info.fingerprint = fp.to_owned();
                        } else if let Some(k) = u.strip_prefix("urn:idn:kind:") {
                            info.kind = k.to_owned();
                        }
                    }
                }
            }
            if info.fingerprint != own_fp {
                return Err(err("certificate fingerprint does not match its key"));
            }
            if check_crl && self.revokes(&info) {
                return Err(err(format!("certificate of {} is revoked", info.name)));
            }
            Ok(info)
        })
    }
}

impl Anchor {
    /// Whether the revocations held name the certificate `info` was read from.
    pub(crate) fn revokes(&self, info: &CertInfo) -> bool {
        self.crl.read_ok().revokes(info)
    }
}

/// A peer's certificate that passed [`Anchor::verify`], kept with that result: asked again
/// ([`still_good`](Self::still_good)) it answers as `verify` would, without checking the
/// signature anew while the site CA is the same. (Each connection's was checked anew every
/// second.) The certificate can't be changed in here: another one is another `Checked`.
#[derive(Debug)]
pub(crate) struct Checked {
    cert: Vec<u8>,
    info: CertInfo,
    /// What checked it: held, so that no later one can be taken for it.
    by: Arc<Anchor>,
}

impl Checked {
    /// Checks `cert` ([`Anchor::verify`]) and keeps what it says.
    pub(crate) fn new(anchor: &Arc<Anchor>, cert: Vec<u8>) -> io::Result<Checked> {
        let info = anchor.verify(&cert)?;
        Ok(Checked {
            cert,
            info,
            by: anchor.clone(),
        })
    }

    /// What the certificate says.
    pub(crate) fn info(&self) -> &CertInfo {
        &self.info
    }

    /// Whether `anchor`, what this device trusts now, takes the certificate: by the
    /// revocations held each time, and checked whole when it isn't the anchor that checked it last
    /// (another site, or this one joined again).
    pub(crate) fn still_good(&mut self, anchor: &Arc<Anchor>) -> bool {
        if Arc::ptr_eq(&self.by, anchor) {
            return !anchor.revokes(&self.info);
        }
        match anchor.verify(&self.cert) {
            Ok(info) => {
                self.info = info;
                self.by = anchor.clone();
                true
            }
            Err(_) => false,
        }
    }
}

impl Anchor {
    /// A TLS client for machine `machine`'s HTTPS ports (its Node panel, the display
    /// service's 29223; §E.10.11): the site CA alone trusted, and the certificate must be
    /// that machine's (its device fingerprint, `DeviceHealth.fingerprint`), at whatever
    /// address it was reached (127.0.0.1, a changed IP): another site machine with a valid
    /// certificate of its own can't answer for it. TLS 1.3 with Ed25519 offered (else the
    /// port presents its own self-signed certificate); no client certificate.
    pub fn lan_client_config(self: &Arc<Self>, machine: &str) -> io::Result<rustls::ClientConfig> {
        let provider = crate::secure::crypto_provider();
        let v = LanVerifier {
            anchor: self.clone(),
            machine: machine.trim().to_ascii_lowercase(),
            algs: provider.signature_verification_algorithms,
        };
        Ok(rustls::ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(err)?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(v))
            .with_no_client_auth())
    }
}

/// Checks a machine's HTTPS certificate against the site CA and its fingerprint (the name
/// it was reached by doesn't matter: the fingerprint is the stronger check).
#[derive(Debug)]
struct LanVerifier {
    anchor: Arc<Anchor>,
    machine: String,
    algs: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for LanVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        self.anchor
            .verify_lan_of(end_entity.as_ref(), &self.machine)
            .map(|_| ServerCertVerified::assertion())
            .map_err(|e| rustls::Error::General(format!("not machine {}: {e}", self.machine)))
    }
    crate::secure::ed25519_tls13_signatures!(algs);
}

/// A device's TLS credentials for `secure/2` (§E.10.7): its key, its certificate, and
/// the anchor it checks peers against.
#[derive(Debug)]
pub struct DeviceCreds {
    /// The device key.
    pub key: KeyFile,
    /// Its certificate from the site CA.
    pub cert_der: Vec<u8>,
    /// The site CA and CRL.
    pub anchor: Arc<Anchor>,
}

impl DeviceCreds {
    /// TLS 1.3 client configuration, presenting the device certificate.
    pub fn client_config(self: &Arc<Self>, alpn: &[u8]) -> io::Result<rustls::ClientConfig> {
        self.client_config_for(alpn, None)
    }

    /// As [`DeviceCreds::client_config`], also requiring the server's certificate to be
    /// of `kind` (`urn:idn:kind:`): the trust connection talks only to the authority
    /// (§E.10.2), never to another enrolled device posing as it.
    pub fn client_config_for(
        self: &Arc<Self>,
        alpn: &[u8],
        kind: Option<&'static str>,
    ) -> io::Result<rustls::ClientConfig> {
        let provider = crate::secure::crypto_provider();
        let mut v = DeviceVerifier::new(self.anchor.clone(), &provider);
        v.server_kind = kind;
        crate::secure::tls13_client(
            &provider,
            Arc::new(v),
            self.key
                .certified(vec![CertificateDer::from(self.cert_der.clone())], &provider)?,
            alpn,
        )
    }

    /// TLS 1.3 server configuration, requiring a device certificate from the client.
    pub fn server_config(self: &Arc<Self>, alpn: &[u8]) -> io::Result<rustls::ServerConfig> {
        self.server_config_with(alpn, true)
    }

    /// As [`DeviceCreds::server_config`]; without `check_crl`, revoked clients complete
    /// the handshake (the authority's trust connection only).
    pub fn server_config_with(
        self: &Arc<Self>,
        alpn: &[u8],
        check_crl: bool,
    ) -> io::Result<rustls::ServerConfig> {
        let provider = crate::secure::crypto_provider();
        let mut v = DeviceVerifier::new(self.anchor.clone(), &provider);
        v.check_crl = check_crl;
        crate::secure::tls13_server(
            &provider,
            Arc::new(v),
            self.key
                .certified(vec![CertificateDer::from(self.cert_der.clone())], &provider)?,
            alpn,
        )
    }
}

/// Accepts certificates issued by the site CA and not revoked, in both directions.
#[derive(Debug)]
struct DeviceVerifier {
    anchor: Arc<Anchor>,
    algs: WebPkiSupportedAlgorithms,
    check_crl: bool,
    /// The kind a server's certificate must have, if any.
    server_kind: Option<&'static str>,
}

impl DeviceVerifier {
    fn new(anchor: Arc<Anchor>, provider: &CryptoProvider) -> Self {
        DeviceVerifier {
            anchor,
            algs: provider.signature_verification_algorithms,
            check_crl: true,
            server_kind: None,
        }
    }

    fn check(&self, end_entity: &CertificateDer<'_>) -> Result<CertInfo, rustls::Error> {
        self.anchor
            .verify_with(end_entity.as_ref(), self.check_crl)
            .map_err(|e| rustls::Error::General(e.to_string()))
    }
}

impl ServerCertVerifier for DeviceVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let info = self.check(end_entity)?;
        match self.server_kind {
            Some(k) if info.kind != k => Err(rustls::Error::General(format!(
                "the server is \"{}\" ({}), not the site {k}",
                info.name, info.kind
            ))),
            _ => Ok(ServerCertVerified::assertion()),
        }
    }
    crate::secure::ed25519_tls13_signatures!(algs);
}

impl ClientCertVerifier for DeviceVerifier {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }
    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        self.check(end_entity)
            .map(|_| ClientCertVerified::assertion())
    }
    crate::secure::ed25519_tls13_signatures!(algs);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair() -> (std::net::TcpStream, std::net::TcpStream) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let c = std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
        (c, l.accept().unwrap().0)
    }

    /// A key of ours that other accounts may read is made private again and used, not
    /// replaced.
    #[cfg(unix)]
    #[test]
    fn a_key_others_may_read_is_made_private() {
        use std::os::unix::fs::PermissionsExt;
        let d = idn_common::testing::TempDir::new("idn-key-file");
        let path = d.join("device.key");
        let made = KeyFile::load_or_create(&path).unwrap();
        assert_eq!(KeyFile::load_or_create(&path).unwrap().public, made.public);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(KeyFile::load_or_create(&path).unwrap().public, made.public);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(std::fs::read(&path).unwrap(), made.pkcs8());
    }

    #[test]
    fn lan_certificates_name_the_machine_and_serve_https_only() {
        let ca = Ca::from_key(KeyFile::generate().unwrap()).unwrap();
        let anchor = Anchor::new(ca.cert_der()).unwrap();
        let dev = KeyFile::generate().unwrap();
        let ip: std::net::IpAddr = "192.168.1.20".parse().unwrap();
        let der = ca
            .issue_lan(
                &dev.spki(),
                "BOOTH",
                &["booth".into(), "localhost".into()],
                &[ip],
            )
            .unwrap();
        let c = anchor.verify_lan(&der, &dev.public).unwrap();
        assert_eq!(c.names, ["booth", "localhost"]);
        assert_eq!(c.ips, [ip]);
        assert!(c.valid_for(LAN_CERT_LIFE / 2));
        assert!(!c.valid_for(LAN_CERT_LIFE));
        // Another key's, or another site's: refused.
        assert!(
            anchor
                .verify_lan(&der, &KeyFile::generate().unwrap().public)
                .is_err()
        );
        let other = Anchor::new(
            Ca::from_key(KeyFile::generate().unwrap())
                .unwrap()
                .cert_der(),
        )
        .unwrap();
        assert!(other.verify_lan(&der, &dev.public).is_err());
        // Never a device certificate for secure/2.
        assert!(anchor.verify(&der).is_err());
        // A device certificate isn't one for HTTPS either (it carries no names): it
        // passes this check (server authentication) but names nothing.
        let (dev_der, _) = ca.issue(&dev.spki(), "BOOTH", "app").unwrap();
        let d = anchor.verify_lan(&dev_der, &dev.public).unwrap();
        assert!(d.names.is_empty() && d.ips.is_empty());
        // By the machine's fingerprint (a pinned client): its LAN certificate
        // only, not its secure/2 one, nor another machine's.
        assert!(anchor.verify_lan_of(&der, &dev.fingerprint()).is_ok());
        assert!(
            anchor
                .verify_lan_of(&der, &dev.fingerprint().to_ascii_uppercase())
                .is_ok()
        );
        assert!(anchor.verify_lan_of(&dev_der, &dev.fingerprint()).is_err());
        assert!(
            anchor
                .verify_lan_of(&der, &KeyFile::generate().unwrap().fingerprint())
                .is_err()
        );
        assert!(other.verify_lan_of(&der, &dev.fingerprint()).is_err());
        let p = pem("CERTIFICATE", &ca.cert_der());
        assert!(p.starts_with("-----BEGIN CERTIFICATE-----\n"));
        assert!(p.lines().all(|l| l.len() <= 64));
    }

    /// The two fingerprints of one certificate differ, and a check by the machine's takes
    /// only its key's.
    #[test]
    fn a_machine_is_known_by_its_keys_fingerprint_only() {
        let ca = Ca::from_key(KeyFile::generate().unwrap()).unwrap();
        let anchor = Anchor::new(ca.cert_der()).unwrap();
        let dev = KeyFile::generate().unwrap();
        let der = ca
            .issue_lan(&dev.spki(), "BOOTH", &["booth".into()], &[])
            .unwrap();
        let of_key = KeyFingerprint::of_spki(&dev.spki());
        let of_cert = CertFingerprint::of(&der);
        assert_ne!(of_key.as_bytes(), of_cert.as_bytes());
        assert_eq!(of_key.to_string(), dev.fingerprint());
        assert_eq!(key_fingerprint(&dev.spki()), dev.fingerprint());
        assert_eq!(key_fingerprint_in(&der), Some(dev.fingerprint()));
        assert!(anchor.verify_lan_of(&der, &of_key.to_string()).is_ok());
        let of_cert = KeyFingerprint::from_bytes(*of_cert.as_bytes()).to_string();
        assert!(anchor.verify_lan_of(&der, &of_cert).is_err());
    }

    #[test]
    fn issue_verify_and_revoke() {
        let ca = Ca::from_key(KeyFile::generate().unwrap()).unwrap();
        // The CA certificate is the same each time it is rebuilt from the key.
        let again = Ca::from_key(KeyFile::from_pkcs8(ca.key().pkcs8().to_vec()).unwrap()).unwrap();
        assert_eq!(ca.cert_der(), again.cert_der());

        let dev = KeyFile::generate().unwrap();
        let (der, info) = ca.issue(&dev.spki(), "SANCTUARY (Program)", "app").unwrap();
        let anchor = Anchor::new(ca.cert_der()).unwrap();
        let got = anchor.verify(&der).unwrap();
        assert_eq!(got, info);
        assert!(got.kind == "app" && got.fingerprint == dev.fingerprint());

        // A certificate from another CA is refused.
        let other = Ca::from_key(KeyFile::generate().unwrap()).unwrap();
        let (bad, _) = other.issue(&dev.spki(), "X", "app").unwrap();
        assert!(anchor.verify(&bad).is_err());

        // Revocation by CRL; one that brings nothing new is ignored; forged CRLs refused.
        let crl1 = ca.crl(1, std::slice::from_ref(&info.serial)).unwrap();
        assert!(anchor.accept_crl(&crl1).unwrap().is_some());
        assert!(anchor.verify(&der).is_err());
        assert!(
            anchor
                .accept_crl(&ca.crl(1, &[]).unwrap())
                .unwrap()
                .is_none(),
            "same number ignored"
        );
        assert!(
            anchor.accept_crl(&other.crl(9, &[]).unwrap()).is_err(),
            "foreign CRL"
        );
        assert!(
            anchor
                .accept_crl(&ca.crl(2, &[]).unwrap())
                .unwrap()
                .is_some()
        );
        assert!(
            anchor.verify(&der).is_err(),
            "still revoked: a newer CRL without it takes nothing back"
        );
        // An older list (kept from before a revocation, or sent again by someone) doesn't
        // take the revocations of the newer one back.
        let crl5 = ca.crl(5, std::slice::from_ref(&info.serial)).unwrap();
        assert!(anchor.accept_crl(&crl5).unwrap().is_some());
        let older = anchor.accept_crl(&ca.crl(4, &[]).unwrap()).unwrap();
        assert!(older.is_none(), "an older number ignored");
        assert_eq!(anchor.crl.read_ok().number, 5);
        assert!(anchor.verify(&der).is_err(), "still revoked");
    }

    /// A machine revoked by its fingerprint: every certificate it had until then is refused,
    /// its serial listed or not; one issued as it is let in again isn't.
    #[test]
    fn a_machine_is_revoked_by_its_fingerprint_until_let_in_again() {
        let ca = Ca::from_key(KeyFile::generate().unwrap()).unwrap();
        let anchor = Arc::new(Anchor::new(ca.cert_der()).unwrap());
        let dev = KeyFile::generate().unwrap();
        let (old, info) = ca.issue(&dev.spki(), "BOOTH", "app").unwrap();
        let (other, _) = ca
            .issue(&KeyFile::generate().unwrap().spki(), "HALL", "app")
            .unwrap();
        let mut held = Checked::new(&anchor, old.clone()).unwrap();
        let at = info.issued;
        let machines = BTreeMap::from([(dev.fingerprint(), at)]);
        let got = anchor
            .accept_crl(&ca.crl_with(1, &[], &machines).unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(got.machines, machines);
        assert!(got.serials.is_empty() && got.revokes(&info));
        assert!(anchor.verify(&old).is_err() && !held.still_good(&anchor));
        assert!(anchor.verify_with(&old, false).is_ok());
        assert!(anchor.verify(&other).is_ok());
        let (new, info) = ca
            .issue_after(&dev.spki(), "BOOTH", "app", Some(at))
            .unwrap();
        assert!(info.issued > at, "in the same second too");
        assert_eq!(anchor.verify(&new).unwrap(), info);
        // Revoked once more: the later time counts, an older list doesn't take it back.
        let again = BTreeMap::from([(dev.fingerprint(), info.issued)]);
        anchor
            .accept_crl(&ca.crl_with(2, &[], &again).unwrap())
            .unwrap();
        assert!(anchor.verify(&new).is_err());
        let older = ca.crl_with(3, &[], &machines).unwrap();
        assert!(anchor.accept_crl(&older).unwrap().is_some());
        assert_eq!(anchor.crl.read_ok().machines, again);
        assert!(anchor.verify(&new).is_err());
    }

    /// The lists held only grow: what a newer one lacks is kept in the CRL that had it, which
    /// goes along wherever the lists are kept or handed on, until a newer one has it all.
    #[test]
    fn revocation_lists_only_grow() {
        let ca = Ca::from_key(KeyFile::generate().unwrap()).unwrap();
        let anchor = || Anchor::new(ca.cert_der()).unwrap();
        let (a, b, m) = (vec![0x11; 16], vec![0x22; 16], "ab".repeat(32));
        let machines = BTreeMap::from([(m.clone(), 1_700_000_000)]);
        let before = ca.crl_with(5, std::slice::from_ref(&a), &machines).unwrap();
        // (As a site restored from a backup issues it.)
        let restored = ca.crl(9, std::slice::from_ref(&b)).unwrap();
        let x = anchor();
        x.accept_crl(&before).unwrap();
        let got = x.accept_crl(&restored).unwrap().unwrap();
        assert_eq!(got.number, 9);
        assert_eq!(got.serials, BTreeSet::from([a.clone(), b.clone()]));
        assert_eq!(got.machines, machines);
        assert_eq!(got.der, [restored.clone(), before.clone()].concat());
        assert!(x.accept_crl(&restored).unwrap().is_none(), "nothing new");
        assert!(x.accept_crl(&got.der).unwrap().is_none());
        // Handed on, read back from a file, or come in the other order: the same.
        assert_eq!(anchor().accept_crl(&got.der).unwrap().unwrap(), got);
        assert_eq!(anchor().read_crl(&got.der).unwrap(), got);
        let y = anchor();
        y.accept_crl(&restored).unwrap();
        assert_eq!(y.accept_crl(&before).unwrap().unwrap(), got);
        let merged = |held: &[u8]| merged_crls(&ca.cert_der(), held, &restored).unwrap();
        assert_eq!(merged(&before), got.der);
        assert_eq!(merged(b""), restored);
        assert_eq!(merged(b"damaged"), restored);
        // A file cut short, or with another CA's list in it: what is before that counts.
        let cut = &got.der[..got.der.len() - 1];
        assert_eq!(merged(cut), restored);
        let kept = anchor();
        let (now, bad) = kept.accept_kept(&[&before[..], cut].concat());
        assert_eq!(now.unwrap(), got);
        assert!(bad.is_some());
        // A new one that isn't the site's changes nothing, and none at all neither.
        assert!(merged_crls(&ca.cert_der(), &before, &restored[1..]).is_err());
        assert_eq!(merged_crls(&ca.cert_der(), &before, b"").unwrap(), before);
        // As messages: one, or each by itself where they don't fit together.
        assert_eq!(got.in_messages(got.der.len()), [&got.der[..]]);
        assert_eq!(
            got.in_messages(got.der.len() - 1),
            [&restored[..], &before[..]]
        );
        assert_eq!(
            got.in_messages(restored.len().min(before.len()) - 1).len(),
            0
        );
        assert!(Crl::default().in_messages(9).is_empty());
        // Over and over in one offer: refused before the signatures are checked for long.
        let many = restored.repeat(MAX_CRLS + 1);
        assert!(anchor().read_crl(&many).is_err());
        assert!(anchor().read_crl(&many[restored.len()..]).is_ok());
        assert_eq!(anchor().accept_crl(&many).unwrap().unwrap().der, restored);
        for n in 0..before.len() {
            assert!(anchor().accept_crl(&before[..n]).is_err(), "cut at {n}");
        }
        // One that has it all: alone again.
        let all = ca.crl_with(10, &[a, b], &machines).unwrap();
        assert_eq!(x.accept_crl(&all).unwrap().unwrap().der, all);
        // A list of another CA among them, or bytes that are none: nothing taken.
        let other = Ca::from_key(KeyFile::generate().unwrap()).unwrap();
        let foreign = [restored.clone(), other.crl(99, &[]).unwrap()].concat();
        let z = anchor();
        assert!(z.accept_crl(&foreign).is_err());
        assert!(z.accept_crl(&[restored, b"x".to_vec()].concat()).is_err());
        assert!(z.accept_crl(b"").is_err());
        assert_eq!(z.crl.read_ok().number, 0);
    }

    /// A peer's certificate is checked once; a revocation, another certificate and another
    /// CA count at the very next look.
    #[test]
    fn a_checked_certificate_is_checked_anew_only_when_something_changed() {
        let count = |a: &Anchor| a.signatures.load(std::sync::atomic::Ordering::Relaxed);
        let ca = Ca::from_key(KeyFile::generate().unwrap()).unwrap();
        let other = Ca::from_key(KeyFile::generate().unwrap()).unwrap();
        let anchor = |ca: &Ca| Arc::new(Anchor::new(ca.cert_der()).unwrap());
        let site = anchor(&ca);
        let dev = KeyFile::generate().unwrap();
        let (der, info) = ca.issue(&dev.spki(), "BOOTH", "app").unwrap();
        let mut c = Checked::new(&site, der.clone()).unwrap();
        assert_eq!(c.info(), &info);
        assert_eq!(count(&site), 1);
        for _ in 0..5 {
            assert!(c.still_good(&site));
        }
        assert_eq!(count(&site), 1, "unchanged: not checked again");
        // A list that doesn't name it changes nothing, one that does ends it at once.
        site.accept_crl(&ca.crl(1, &[vec![0x55; 16]]).unwrap())
            .unwrap();
        assert!(c.still_good(&site));
        site.accept_crl(&ca.crl(2, std::slice::from_ref(&info.serial)).unwrap())
            .unwrap();
        assert!(!c.still_good(&site));
        assert!(Checked::new(&site, der.clone()).is_err());
        // A newer list without it takes nothing back, as `verify` has it.
        site.accept_crl(&ca.crl(3, &[]).unwrap()).unwrap();
        assert!(!c.still_good(&site) && site.verify(&der).is_err());
        // Another certificate in its place: checked itself.
        let before = count(&site);
        let (foreign, _) = other.issue(&dev.spki(), "BOOTH", "app").unwrap();
        assert!(Checked::new(&site, foreign).is_err());
        let (renewed, _) = ca.issue(&dev.spki(), "BOOTH", "app").unwrap();
        assert!(Checked::new(&site, renewed).is_ok());
        assert_eq!(count(&site), before + 2);
        // Another site's CA: refused at once, and still by its own.
        let elsewhere = anchor(&other);
        assert!(!c.still_good(&elsewhere));
        assert_eq!(count(&elsewhere), 1);
        // The same CA held anew (joined again): checked once by it, its own list counts.
        let again = anchor(&ca);
        assert!(c.still_good(&again) && c.still_good(&again));
        assert_eq!(count(&again), 1);
        again
            .accept_crl(&ca.crl(4, std::slice::from_ref(&info.serial)).unwrap())
            .unwrap();
        assert!(!c.still_good(&again));
    }

    /// An HTTPS certificate held from its one check is refused from the moment it ends, by
    /// the clock alone. A device certificate's dates aren't looked at (it is issued until
    /// 9999): held from its check or checked anew, the answer is the same.
    #[test]
    fn a_held_certificate_ends_by_the_clock() {
        let count = |a: &Anchor| a.signatures.load(std::sync::atomic::Ordering::Relaxed);
        let ca = Ca::from_key(KeyFile::generate().unwrap()).unwrap();
        let anchor = Arc::new(Anchor::new(ca.cert_der()).unwrap());
        let dev = KeyFile::generate().unwrap();
        let fp = dev.fingerprint();
        let made = |sans: Vec<String>, ends_in: time::Duration| {
            let mut p = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
            p.subject_alt_names = sans
                .into_iter()
                .map(|u| rcgen::SanType::URI(rcgen::string::Ia5String::try_from(u).unwrap()))
                .collect();
            let now = time::OffsetDateTime::now_utc();
            p.not_before = now - time::Duration::days(8);
            p.not_after = now + ends_in;
            p.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
            p.signed_by(&RawKey(dev.public), &ca.issuer().unwrap())
                .unwrap()
                .der()
                .to_vec()
        };
        let der = made(vec![format!("{LAN_URN}{fp}")], time::Duration::seconds(3));
        let held = anchor.verify_lan(&der, &dev.public).unwrap();
        assert!(held.valid_for(std::time::Duration::ZERO));
        assert_eq!(count(&anchor), 1);
        idn_common::testing::wait_for(
            "the certificate's end",
            std::time::Duration::from_secs(10),
            || !held.valid_for(std::time::Duration::ZERO),
        );
        assert_eq!(count(&anchor), 1, "by the clock alone");
        assert!(anchor.verify_lan(&der, &dev.public).is_err());
        let device = vec![format!("urn:idn:fp:{fp}"), "urn:idn:kind:app".to_owned()];
        let past = made(device, -time::Duration::hours(1));
        let mut c = Checked::new(&anchor, past.clone()).unwrap();
        assert_eq!(c.still_good(&anchor), anchor.verify(&past).is_ok());
    }

    #[test]
    fn mutual_tls_with_device_certificates() {
        let ca = Ca::from_key(KeyFile::generate().unwrap()).unwrap();
        let creds = |name: &str| {
            let k = KeyFile::generate().unwrap();
            let (der, _) = ca.issue(&k.spki(), name, "app").unwrap();
            Arc::new(DeviceCreds {
                key: k,
                cert_der: der,
                anchor: Arc::new(Anchor::new(ca.cert_der()).unwrap()),
            })
        };
        let (a, b) = (creds("A"), creds("B"));
        let (c, s) = pair();
        let srv = std::thread::spawn(move || {
            let conn =
                rustls::ServerConnection::new(Arc::new(b.server_config(b"t").unwrap())).unwrap();
            crate::secure::wrap(s, rustls::Connection::Server(conn)).map(|_| ())
        });
        let conn = rustls::ClientConnection::new(
            Arc::new(a.client_config(b"t").unwrap()),
            "idn-site".try_into().unwrap(),
        )
        .unwrap();
        assert!(crate::secure::wrap(c, rustls::Connection::Client(conn)).is_ok());
        assert!(srv.join().unwrap().is_ok());

        // A device from another site is refused by the server.
        let other_ca = Ca::from_key(KeyFile::generate().unwrap()).unwrap();
        let k = KeyFile::generate().unwrap();
        let (der, _) = other_ca.issue(&k.spki(), "EVIL", "app").unwrap();
        let evil = Arc::new(DeviceCreds {
            key: k,
            cert_der: der,
            anchor: Arc::new(Anchor::new(other_ca.cert_der()).unwrap()),
        });
        let good = creds("C");
        let (c, s) = pair();
        let srv = std::thread::spawn(move || {
            let conn =
                rustls::ServerConnection::new(Arc::new(good.server_config(b"t").unwrap())).unwrap();
            crate::secure::wrap(s, rustls::Connection::Server(conn)).map(|_| ())
        });
        let conn = rustls::ClientConnection::new(
            Arc::new(evil.client_config(b"t").unwrap()),
            "idn-site".try_into().unwrap(),
        )
        .unwrap();
        let _ = crate::secure::wrap(c, rustls::Connection::Client(conn));
        assert!(srv.join().unwrap().is_err());
    }

    #[test]
    fn the_trust_connection_only_accepts_the_authority() {
        let ca = Ca::from_key(KeyFile::generate().unwrap()).unwrap();
        let creds = |name: &str, kind: &str| {
            let k = KeyFile::generate().unwrap();
            let (der, _) = ca.issue(&k.spki(), name, kind).unwrap();
            Arc::new(DeviceCreds {
                key: k,
                cert_der: der,
                anchor: Arc::new(Anchor::new(ca.cert_der()).unwrap()),
            })
        };
        let device = creds("Stage", "output");
        for (server, ok) in [
            (creds("Lobby", "app"), false),
            (creds("IDN site authority", "authority"), true),
        ] {
            let (c, s) = pair();
            let srv = std::thread::spawn(move || {
                let conn =
                    rustls::ServerConnection::new(Arc::new(server.server_config(b"t").unwrap()))
                        .unwrap();
                let _ = crate::secure::wrap(s, rustls::Connection::Server(conn));
            });
            let conn = rustls::ClientConnection::new(
                Arc::new(device.client_config_for(b"t", Some("authority")).unwrap()),
                "idn-site".try_into().unwrap(),
            )
            .unwrap();
            let r = crate::secure::wrap(c, rustls::Connection::Client(conn));
            assert_eq!(r.is_ok(), ok, "{:?}", r.err());
            drop(r);
            srv.join().unwrap();
        }
    }

    #[test]
    fn files_differing_only_by_extension_never_swap_contents() {
        let dir = idn_common::testing::TempDir::new("pki-tmp");
        let threads: Vec<_> = ["key", "crt"]
            .into_iter()
            .map(|ext| {
                let p = dir.join(format!("server.{ext}"));
                std::thread::spawn(move || {
                    for i in 0..200 {
                        idn_common::fsutil::write_private(&p, format!("{ext} {i}").as_bytes())
                            .unwrap();
                        let got = std::fs::read_to_string(&p).unwrap();
                        assert!(got.starts_with(ext), "server.{ext} holds {got:?}");
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let left: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().collect();
        assert_eq!(left.len(), 2, "no temporary files left behind");
    }

    /// A machine's HTTPS certificate is good for server authentication and until it expires,
    /// no longer: its expiry is the only end of a revoked machine's.
    #[test]
    fn an_https_certificate_is_checked_for_its_use_and_its_end() {
        use rcgen::ExtendedKeyUsagePurpose::{ClientAuth, ServerAuth};
        let ca = Ca::from_key(KeyFile::generate().unwrap()).unwrap();
        let anchor = Arc::new(Anchor::new(ca.cert_der()).unwrap());
        let dev = KeyFile::generate().unwrap();
        let fp = dev.fingerprint();
        let made = |uses: Vec<rcgen::ExtendedKeyUsagePurpose>, ends_in: time::Duration| {
            let mut p = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
            let urn = format!("urn:idn:lan:{fp}");
            p.subject_alt_names = vec![rcgen::SanType::URI(
                rcgen::string::Ia5String::try_from(urn).unwrap(),
            )];
            let now = time::OffsetDateTime::now_utc();
            p.not_before = now - time::Duration::days(8);
            p.not_after = now + ends_in;
            p.extended_key_usages = uses;
            p.signed_by(&RawKey(dev.public), &ca.issuer().unwrap())
                .unwrap()
                .der()
                .to_vec()
        };
        let hour = time::Duration::hours(1);
        let verifier = LanVerifier {
            anchor: anchor.clone(),
            machine: fp.clone(),
            algs: crate::secure::crypto_provider().signature_verification_algorithms,
        };
        for (what, der, why) in [
            ("good", made(vec![ServerAuth], hour), None),
            ("expired", made(vec![ServerAuth], -hour), Some("expired")),
            (
                "for clients",
                made(vec![ClientAuth], hour),
                Some("not for server authentication"),
            ),
            (
                "for no use named",
                made(Vec::new(), hour),
                Some("not for server authentication"),
            ),
        ] {
            let by_client = verifier.verify_server_cert(
                &CertificateDer::from(der.clone()),
                &[],
                &"booth".try_into().unwrap(),
                &[],
                UnixTime::now(),
            );
            for r in [
                anchor.verify_lan(&der, &dev.public).map(|_| ()),
                anchor.verify_lan_of(&der, &fp).map(|_| ()),
                by_client.map(|_| ()).map_err(err),
            ] {
                match (why, r) {
                    (None, r) => r.unwrap_or_else(|e| panic!("{what}: {e}")),
                    (Some(why), Err(e)) => assert!(e.to_string().contains(why), "{what}: {e}"),
                    (Some(_), Ok(())) => panic!("{what}: taken"),
                }
            }
        }
    }
}
