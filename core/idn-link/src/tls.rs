//! TLS for the link (idn-link.md §L.4), the same over QUIC and inside a WebSocket: TLS 1.3, Ed25519
//! site certificates (§E.10.5). The Site Manager offers two ALPNs: `idn-machine/1`
//! for enrolled machines (their certificate checked against the site CA and its CRL) and
//! `idn-machine-join/1` for a machine joining with a token, which has no certificate
//! yet and pins the CA by the token's fingerprint.

use idn_common::sync::LockOk as _;
use idn_open_protocol::trust::pki::{Anchor, CertInfo, DeviceCreds, KeyFile, fingerprint};
use rustls::DistinguishedName;
use rustls::client::danger::{ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, WebPkiSupportedAlgorithms};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use std::io;
use std::sync::{Arc, Mutex};

/// The ALPN of an enrolled machine's link: its certificate is checked against the site CA
/// and its CRL.
pub const ALPN_LINK: &[u8] = b"idn-machine/1";
/// The ALPN of a machine joining with a token (idn-site-manager.md §SM.4.4): no certificate yet; it pins the CA
/// by the token's fingerprint.
pub const ALPN_JOIN: &[u8] = b"idn-machine-join/1";
/// The name TLS is told on the WebSocket; certificates are checked by key, not by name.
/// (Over QUIC a machine sends its site's name, [`site_name`].)
pub const SERVER_NAME: &str = "idn-site-manager";

/// What a site's name ends with ([`site_name`]).
pub const SITE_NAME_END: &str = ".site.idn";

/// The name a site goes by on a UDP port several sites share (idn-link.md §L.4.1): the TLS
/// server name its machines send over QUIC, which picks the site's service on that port.
/// Made from the site CA's fingerprint as tokens carry it (the SHA-256 of the CA's public
/// key, §E.10.1): its first 16 bytes in lower-case hex, then [`SITE_NAME_END`]. Only a
/// name: certificates are still checked by key, whatever was sent.
pub fn site_name(ca_fingerprint: &[u8; 32]) -> String {
    format!(
        "{}{SITE_NAME_END}",
        idn_common::hex::hex(&ca_fingerprint[..16])
    )
}

/// [`site_name`] of the site whose CA certificate (DER) is `ca_der`.
pub fn site_name_of(ca_der: &[u8]) -> io::Result<String> {
    site_name_of_anchor(&Anchor::new(ca_der.to_vec())?)
}

/// [`site_name`] of the site whose CA `anchor` holds.
pub fn site_name_of_anchor(anchor: &Anchor) -> io::Result<String> {
    let spki = anchor.ca_der_spki()?;
    Ok(site_name(&idn_open_protocol::hash::sha256(&spki)))
}

use idn_common::err::other as err;

fn provider() -> Arc<CryptoProvider> {
    idn_open_protocol::secure::crypto_provider()
}

/// The Site Manager's TLS: its authority certificate with the CA after it (a joining
/// machine checks the CA against its token), a client certificate asked for but not
/// required (a joining machine has none; [`peer`] says what was presented).
pub fn server_config(creds: &Arc<DeviceCreds>, ca_der: &[u8]) -> io::Result<rustls::ServerConfig> {
    let t = door_tls(creds, ca_der)?;
    let mut c = rustls::ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(err)?
        .with_client_cert_verifier(t.clients.expect("the link asks for a certificate"))
        .with_cert_resolver(t.certs);
    c.alpn_protocols = t.alpns;
    // QUIC (quinn) wants either no early data or all of it allowed; none here.
    c.max_early_data_size = 0;
    Ok(c)
}

/// The same as the machine link's service on the site's door (idn-nat.md §NAT.6): its
/// ALPNs, certificate and client check.
pub fn door_tls(creds: &Arc<DeviceCreds>, ca_der: &[u8]) -> io::Result<idn_nat::door::ServiceTls> {
    let p = provider();
    let chain = vec![
        CertificateDer::from(creds.cert_der.clone()),
        CertificateDer::from(ca_der.to_vec()),
    ];
    Ok(idn_nat::door::ServiceTls {
        alpns: vec![ALPN_LINK.to_vec(), ALPN_JOIN.to_vec()],
        certs: creds.key.certified(chain, &p)?,
        clients: Some(Arc::new(OptionalDevice {
            anchor: creds.anchor.clone(),
            algs: p.signature_verification_algorithms,
        })),
    })
}

/// An enrolled machine's TLS: its certificate, and the server must be the site's
/// authority.
pub fn client_config(creds: &Arc<DeviceCreds>) -> io::Result<rustls::ClientConfig> {
    creds.client_config_for(ALPN_LINK, Some("authority"))
}

/// A joining machine's TLS: no certificate; the server must be the authority of the CA
/// whose fingerprint the token names. The CA certificate it presented is kept in `ca`.
pub fn join_config(
    ca_fingerprint: [u8; 32],
    ca: Arc<Mutex<Option<Vec<u8>>>>,
) -> io::Result<rustls::ClientConfig> {
    let p = provider();
    let mut c = rustls::ClientConfig::builder_with_provider(p.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(err)?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PinnedCa {
            fingerprint: ca_fingerprint,
            seen: ca,
            algs: p.signature_verification_algorithms,
        }))
        .with_no_client_auth();
    c.alpn_protocols = vec![ALPN_JOIN.to_vec()];
    Ok(c)
}

/// What the peer of a Site Manager connection is: an enrolled machine (its certificate
/// checked, not revoked) or a joining one (`None`).
pub fn peer(anchor: &Anchor, certs: Option<&[CertificateDer<'_>]>) -> io::Result<Option<CertInfo>> {
    match certs.and_then(|c| c.first()) {
        None => Ok(None),
        Some(c) => anchor.verify_with(c.as_ref(), true).map(Some),
    }
}

/// A machine's key, stored with its certificate and the site's CA (idn-site-manager.md §SM.4.4).
pub fn creds(
    key: KeyFile,
    cert_der: Vec<u8>,
    ca_der: Vec<u8>,
    crl: Option<&[u8]>,
) -> io::Result<Arc<DeviceCreds>> {
    let anchor = Anchor::new(ca_der)?;
    if let Some(crl) = crl.filter(|c| !c.is_empty()) {
        anchor.accept_crl(crl)?;
    }
    Ok(Arc::new(DeviceCreds {
        key,
        cert_der,
        anchor: Arc::new(anchor),
    }))
}

#[derive(Debug)]
struct OptionalDevice {
    anchor: Arc<Anchor>,
    algs: WebPkiSupportedAlgorithms,
}

impl ClientCertVerifier for OptionalDevice {
    fn offer_client_auth(&self) -> bool {
        true
    }
    fn client_auth_mandatory(&self) -> bool {
        false
    }
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }
    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        self.anchor
            .verify_with(end_entity.as_ref(), true)
            .map(|_| ClientCertVerified::assertion())
            .map_err(|e| rustls::Error::General(e.to_string()))
    }
    idn_pin::ed25519_tls13_signatures!(algs);
}

#[derive(Debug)]
struct PinnedCa {
    fingerprint: [u8; 32],
    seen: Arc<Mutex<Option<Vec<u8>>>>,
    algs: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for PinnedCa {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let fail = |m: &str| rustls::Error::General(m.into());
        let ca = intermediates
            .first()
            .ok_or_else(|| fail("the Site Manager sent no CA certificate"))?;
        let anchor = Anchor::new(ca.as_ref().to_vec()).map_err(|e| fail(&e.to_string()))?;
        let spki = anchor.ca_der_spki().map_err(|e| fail(&e.to_string()))?;
        let fp = fingerprint(&spki);
        if fp != idn_common::hex::hex(&self.fingerprint) {
            return Err(fail("not the site the token is for (another CA)"));
        }
        let info = anchor
            .verify_with(end_entity.as_ref(), false)
            .map_err(|e| fail(&e.to_string()))?;
        if info.kind != "authority" {
            return Err(fail("the server isn't the site's authority"));
        }
        *self.seen.lock_ok() = Some(ca.as_ref().to_vec());
        Ok(ServerCertVerified::assertion())
    }
    idn_pin::ed25519_tls13_signatures!(algs);
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_open_protocol::trust::pki::Ca;

    #[test]
    fn a_sites_name_is_its_ca_fingerprints_first_half() {
        assert_eq!(
            site_name(&[0u8; 32]),
            "00000000000000000000000000000000.site.idn"
        );
        let mut fp = [0u8; 32];
        for (i, b) in fp.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(17);
        }
        assert_eq!(site_name(&fp), "00112233445566778899aabbccddeeff.site.idn");
        // A DNS name TLS takes as it is.
        assert!(ServerName::try_from(site_name(&fp)).is_ok());
    }

    /// A joining machine knows the fingerprint from its token, an enrolled one has the
    /// CA: both send the same name.
    #[test]
    fn the_token_and_the_ca_give_the_same_name() {
        let ca = Ca::from_key(KeyFile::generate().unwrap()).unwrap();
        let from_token: [u8; 32] = idn_common::hex::unhex(&ca.fingerprint())
            .unwrap()
            .try_into()
            .unwrap();
        let name = site_name_of(&ca.cert_der()).unwrap();
        assert_eq!(name, site_name(&from_token));
        assert_eq!(name, format!("{}.site.idn", &ca.fingerprint()[..32]));
        let other = Ca::from_key(KeyFile::generate().unwrap()).unwrap();
        assert_ne!(site_name_of(&other.cert_der()).unwrap(), name);
    }
}
