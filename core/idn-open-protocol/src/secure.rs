//! Optional encryption between IDN devices that share a site passphrase.
//!
//! Give every IDN device on the site the same passphrase, as one [`SecureConfig`] on
//! the [`PublisherConfig`](crate::api::PublisherConfig) and on each
//! [`InputConfig`](crate::input::InputConfig). Then:
//!
//! - IDN devices with the same passphrase authenticate each other and encrypt
//!   everything: control, tally, video and audio. Video and audio travel over QUIC with
//!   TLS 1.3. If UDP is blocked, they fall back to the encrypted control connection
//!   ([`InputStats::secure_fallback`](crate::input::InputStats::secure_fallback)).
//!   They are never sent unencrypted.
//! - Devices without it (and every NDI device) still connect, unencrypted. That is the
//!   default, "encrypt when possible".
//! - [`SecureConfig::require`] turns that into "require encryption": everything that
//!   can't encrypt is refused.
//! - Once two devices have encrypted, they refuse to talk unencrypted later
//!   ([`StickyStore`]), so an attacker can't quietly strip the encryption.
//!
//! Without a passphrase none of this is used and nothing changes on the network.
//!
//! ```no_run
//! use idn_open_protocol::api::{Publisher, PublisherConfig};
//! use idn_open_protocol::input::{Input, InputConfig};
//! use idn_open_protocol::secure::{SecureConfig, StickyStore};
//!
//! # fn main() -> std::io::Result<()> {
//! // Slow on purpose (about 0.1 s on a modern PC): do it once at start-up.
//! let mut sc = SecureConfig::new("St Mark's AV team")?;
//! sc.sticky = StickyStore::with_file("trusted-devices.txt".into());
//! let publisher = Publisher::new(PublisherConfig { secure: Some(sc.clone()), ..Default::default() })?;
//! let input = Input::open(InputConfig { secure: Some(sc.clone()), ..InputConfig::new("CAM-1 (Main)") })?;
//! // Later, in the UI:
//! println!("encrypted: {}", input.stats().encrypted);
//! # Ok(())
//! # }
//! ```

use idn_common::sync::LockOk as _;
use rustls::DistinguishedName;
use rustls::client::danger::{ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, WebPkiSupportedAlgorithms};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use std::collections::BTreeSet;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

mod config;
mod negotiate;
mod tls;
pub use config::{Creds, SecureConfig, StickyStore, trusted_files, trusted_names};
pub use negotiate::{
    Negotiated, REFUSAL_HOLD, REQUIRES, WAITS, negotiate_receiver, negotiate_sender,
    negotiate_stranger, remember_peer,
};
pub(crate) use negotiate::{instance_at, tell_refused};
use tls::SiteVerifier;
pub(crate) use tls::loopback_pair;
pub use tls::{accept_tls, connect_tls, wrap, wrap_with_peer};

/// ALPN of the TLS session on the control connection (§E.8.3).
#[doc(hidden)]
pub const CONTROL_ALPN: &[u8] = b"idn-control/1";

/// The keys every holder of the site passphrase derives from it. Create it through
/// [`SecureConfig::new`]. It never prints key material.
pub struct SiteKey {
    /// A short public identifier of the passphrase (16 hex digits). Devices with the same
    /// passphrase have the same id. It is safe to show, e.g. "site key 6ccc95d4…", and
    /// helps spot a device configured with a different passphrase.
    pub key_id: String,
    cert: CertificateDer<'static>,
    /// The derived key: here, or held by the IDN Node.
    key: crate::trust::pki::KeyFile,
    public_key: [u8; 32],
    /// `Kjoin` (§E.10.4): proves knowledge of the passphrase when joining site trust;
    /// `None` when the IDN Node holds the passphrase (it joins, programs don't).
    join_key: Option<[u8; 32]>,
}

impl std::fmt::Debug for SiteKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SiteKey({})", self.key_id) // never print key material
    }
}

/// The least length of a passphrase, in characters: anyone on the network can try words
/// against a site that takes joins by passphrase, or against what its devices say in plain
/// text, and one word is stretched once for every site (the stretch has a fixed salt). Eight
/// characters is the least taken, not a good length: a phrase of several words is.
pub const MIN_PASSPHRASE: usize = 8;

/// Refuses a passphrase shorter than [`MIN_PASSPHRASE`].
pub fn check_passphrase(passphrase: &str) -> io::Result<()> {
    if passphrase.chars().count() < MIN_PASSPHRASE {
        return Err(idn_common::err::invalid_input(format_args!(
            "the passphrase is too short: at least {MIN_PASSPHRASE} characters"
        )));
    }
    Ok(())
}

fn hkdf32(psk: &[u8; 32], info: &str) -> [u8; 32] {
    let mut out = [0u8; 32];
    hkdf::Hkdf::<sha2::Sha256>::new(None, psk)
        .expand(info.as_bytes(), &mut out)
        .expect("32 bytes is a valid HKDF length");
    out
}

/// The Ed25519 public key of a certificate, from its parsed SubjectPublicKeyInfo: the
/// key the peer's handshake signature is checked against. (Searching the DER for the
/// SPKI byte pattern instead let a certificate carry the site key in another field, such
/// as the issuer name, while signing with its own key.)
#[doc(hidden)]
pub fn ed25519_public_key(cert_der: &[u8]) -> Option<[u8; 32]> {
    let spki = crate::trust::pki::certificate_spki(cert_der, true).ok()?;
    crate::trust::pki::public_from_spki(&spki)
}

impl SiteKey {
    /// Derives the site key from the passphrase. Deliberately slow and memory-hard
    /// (Argon2id, 64 MiB), so a stolen key id can't be used to guess the passphrase
    /// quickly: do it once at start-up, not per connection. Longer is stronger; one shorter
    /// than [`MIN_PASSPHRASE`] is refused.
    pub fn from_passphrase(passphrase: &str) -> io::Result<Arc<Self>> {
        check_passphrase(passphrase)?;
        Self::from_psk(&Self::psk(passphrase)?)
    }

    /// The Argon2id stretch of the passphrase that every site key is derived from. The
    /// IDN Node keeps this instead of the passphrase itself. (Any passphrase: whoever sets
    /// one checks it first, [`check_passphrase`].)
    #[doc(hidden)]
    pub fn psk(passphrase: &str) -> io::Result<[u8; 32]> {
        let params = argon2::Params::new(64 * 1024, 3, 1, Some(32))
            .map_err(|e| io::Error::other(e.to_string()))?;
        let a2 = argon2::Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params);
        let mut psk = [0u8; 32];
        a2.hash_password_into(passphrase.as_bytes(), b"IDN secure/1 site key", &mut psk)
            .map_err(|e| io::Error::other(e.to_string()))?;
        Ok(psk)
    }

    /// The site key from the stretched passphrase ([`SiteKey::psk`]).
    #[doc(hidden)]
    pub fn from_psk(psk: &[u8; 32]) -> io::Result<Arc<Self>> {
        let psk = *psk;
        let id = hkdf32(&psk, "IDN secure/1 id");
        let join_key = hkdf32(&psk, "IDN trust join");
        let key_id = idn_common::hex::hex(&id[..8]);
        let seed = hkdf32(&psk, "IDN secure/1 cert key");
        // PKCS#8 v1 wrapping of an Ed25519 seed (RFC 8410).
        let mut key_pkcs8 = vec![
            0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22,
            0x04, 0x20,
        ];
        key_pkcs8.extend_from_slice(&seed);
        let kp = rcgen::KeyPair::try_from(key_pkcs8.as_slice())
            .map_err(|e| io::Error::other(e.to_string()))?;
        // A deterministic certificate (§E.8.1 SHOULD): fixed serial, validity and names.
        let mut params = rcgen::CertificateParams::new(vec!["idn-site".to_owned()])
            .map_err(|e| io::Error::other(e.to_string()))?;
        params.serial_number = Some(rcgen::SerialNumber::from(1u64));
        params.not_before = rcgen::date_time_ymd(2000, 1, 1);
        params.not_after = rcgen::date_time_ymd(9999, 12, 31);
        params.distinguished_name = rcgen::DistinguishedName::new();
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, "IDN site");
        let cert = params
            .self_signed(&kp)
            .map_err(|e| io::Error::other(e.to_string()))?;
        let cert = cert.der().clone();
        let public_key = ed25519_public_key(&cert)
            .ok_or_else(|| io::Error::other("derived certificate has no Ed25519 key"))?;
        Ok(Arc::new(SiteKey {
            key_id,
            cert,
            key: crate::trust::pki::KeyFile::from_pkcs8(key_pkcs8)?,
            public_key,
            join_key: Some(join_key),
        }))
    }

    /// The site key held by the IDN Node: its id and certificate (public), signing done by
    /// the Node (spec/extensions/idn-node.md §N.4.4).
    pub(crate) fn remote(
        key_id: &str,
        cert_der: Vec<u8>,
        signer: Arc<dyn crate::trust::pki::RemoteSigner>,
    ) -> io::Result<Arc<Self>> {
        let cert = CertificateDer::from(cert_der);
        let public_key = ed25519_public_key(&cert)
            .ok_or_else(|| io::Error::other("site certificate has no Ed25519 key"))?;
        Ok(Arc::new(SiteKey {
            key_id: key_id.to_owned(),
            cert,
            key: crate::trust::pki::KeyFile::remote(public_key, signer, "site"),
            public_key,
            join_key: None,
        }))
    }

    /// Signs a TLS handshake message with the derived key (the IDN Node, for programs).
    #[doc(hidden)]
    pub fn sign(&self, message: &[u8]) -> io::Result<Vec<u8>> {
        self.key.sign(message)
    }

    /// HMAC-SHA256 with `Kjoin` over `role || device SPKI || CA SPKI` (§E.10.4); zeros for a
    /// key held by the IDN Node, which never joins from a program.
    #[doc(hidden)]
    pub fn join_mac(&self, role: &str, device_spki: &[u8], ca_spki: &[u8]) -> [u8; 32] {
        let k = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &self.join_key.unwrap_or([0; 32]));
        let mut ctx = ring::hmac::Context::with_key(&k);
        for part in [role.as_bytes(), device_spki, ca_spki] {
            ctx.update(part);
        }
        ctx.sign().as_ref().try_into().expect("32-byte HMAC")
    }

    /// The device's passphrase proof, second form (§E.10.4): HMAC-SHA256 with `Kjoin` over
    /// `"device2" || device SPKI || CA SPKI || name || 0 || kind || 0 || at` (`at` the
    /// device's Unix time in seconds, as decimal). The name, kind and time are covered: the
    /// first form, sent in plain text, could be replayed under another name.
    #[doc(hidden)]
    pub fn join_mac2(
        &self,
        device_spki: &[u8],
        ca_spki: &[u8],
        name: &str,
        kind: &str,
        at: u64,
    ) -> [u8; 32] {
        let k = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &self.join_key.unwrap_or([0; 32]));
        let mut ctx = ring::hmac::Context::with_key(&k);
        let at = at.to_string();
        for part in [
            b"device2".as_slice(),
            device_spki,
            ca_spki,
            name.as_bytes(),
            &[0],
            kind.as_bytes(),
            &[0],
            at.as_bytes(),
        ] {
            ctx.update(part);
        }
        ctx.sign().as_ref().try_into().expect("32-byte HMAC")
    }

    /// The derived site certificate (§E.8.1).
    #[doc(hidden)]
    pub fn cert(&self) -> &CertificateDer<'static> {
        &self.cert
    }

    /// The derived certificate's Ed25519 public key.
    pub(crate) fn public_key(&self) -> &[u8; 32] {
        &self.public_key
    }

    /// The derived key, for a TLS configuration's resolver.
    pub(crate) fn certified(
        &self,
        provider: &CryptoProvider,
    ) -> io::Result<Arc<rustls::sign::SingleCertAndKey>> {
        self.key.certified(vec![self.cert.clone()], provider)
    }

    /// The derived key as rustls's signing key.
    pub(crate) fn signing_key(
        &self,
        provider: &CryptoProvider,
    ) -> io::Result<Arc<dyn rustls::sign::SigningKey>> {
        self.key.signing_key(provider)
    }

    /// TLS client configuration for the receiver side.
    #[doc(hidden)]
    pub fn client_config(self: &Arc<Self>) -> io::Result<rustls::ClientConfig> {
        let provider = crate::secure::crypto_provider();
        tls13_client(
            &provider,
            Arc::new(SiteVerifier::new(self.clone(), &provider)),
            self.certified(&provider)?,
            CONTROL_ALPN,
        )
    }

    /// TLS server configuration for the sender side; client certificates are required.
    #[doc(hidden)]
    pub fn server_config(self: &Arc<Self>) -> io::Result<rustls::ServerConfig> {
        let provider = crate::secure::crypto_provider();
        tls13_server(
            &provider,
            Arc::new(SiteVerifier::new(self.clone(), &provider)),
            self.certified(&provider)?,
            CONTROL_ALPN,
        )
    }
}

/// A client's TLS between IDN's own programs: TLS 1.3 alone, the server checked by `check`,
/// `cert` shown to it, one ALPN. (One way it is set up, for site certificates, the passphrase's
/// and linked computers'.)
pub(crate) fn tls13_client(
    provider: &Arc<CryptoProvider>,
    check: Arc<dyn ServerCertVerifier>,
    cert: Arc<dyn rustls::client::ResolvesClientCert>,
    alpn: &[u8],
) -> io::Result<rustls::ClientConfig> {
    let mut c = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(io::Error::other)?
        .dangerous()
        .with_custom_certificate_verifier(check)
        .with_client_cert_resolver(cert);
    c.alpn_protocols = vec![alpn.to_vec()];
    Ok(c)
}

/// The server's side of [`tls13_client`]: the client checked by `check`.
pub(crate) fn tls13_server(
    provider: &Arc<CryptoProvider>,
    check: Arc<dyn ClientCertVerifier>,
    cert: Arc<dyn rustls::server::ResolvesServerCert>,
    alpn: &[u8],
) -> io::Result<rustls::ServerConfig> {
    let mut c = rustls::ServerConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(io::Error::other)?
        .with_client_cert_verifier(check)
        .with_cert_resolver(cert);
    c.alpn_protocols = vec![alpn.to_vec()];
    Ok(c)
}

/// The TLS crypto provider every IDN connection and client uses (idn-pin's, shared with
/// the phone libraries).
pub use idn_pin::crypto_provider;
/// The Ed25519, TLS 1.3 only signature checks of IDN's certificate verifiers.
pub(crate) use idn_pin::ed25519_tls13_signatures;

#[cfg(test)]
mod tests;
