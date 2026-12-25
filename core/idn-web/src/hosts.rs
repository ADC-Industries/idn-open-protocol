//! The panel's certificate, and the Host names a panel answers to.

use super::*;
use idn_common::fsutil::{Saved, read_saved};

/// A self-signed certificate for the panel, made once and kept in `dir`
/// (`panel-p256.key`, `panel-p256.crt`, ECDSA P-256): the TLS configuration and the
/// certificate's SHA-256 fingerprint (to compare with what the browser shows).
pub fn self_signed(dir: &Path, name: &str) -> io::Result<(Arc<rustls::ServerConfig>, String)> {
    let (cert, key_der, fp) = panel_cert(dir, name)?;
    let cfg =
        rustls::ServerConfig::builder_with_provider(idn_open_protocol::secure::crypto_provider())
            .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
            .map_err(io::Error::other)?
            .with_no_client_auth()
            .with_single_cert(
                vec![rustls::pki_types::CertificateDer::from(cert)],
                rustls::pki_types::PrivateKeyDer::Pkcs8(key_der.into()),
            )
            .map_err(io::Error::other)?;
    Ok((Arc::new(cfg), fp))
}

/// The panel's self-signed certificate ([`self_signed`]), made the first time: the
/// certificate (DER), its key (PKCS#8) and its SHA-256 fingerprint.
pub(crate) fn panel_cert(dir: &Path, name: &str) -> io::Result<(Vec<u8>, Vec<u8>, String)> {
    // ECDSA P-256, which every browser accepts: Chromium (Chrome, Edge) doesn't offer
    // Ed25519 in TLS at all (lab), so the machine's Ed25519 key can't serve
    // here. The panels have their own key.
    let key_path = dir.join("panel-p256.key");
    let crt_path = dir.join("panel-p256.crt");
    // Only a key that isn't there, or is no key, is made anew: one that can't be read now
    // (the wrong access, a disk error) may be fine later, and a new certificate would make
    // every client that pinned this one refuse the panel.
    let read = read_saved(&key_path, |b| {
        rcgen::KeyPair::try_from(b).ok().map(|_| b.to_vec())
    });
    let saved = match read {
        Saved::Read(k) => k,
        Saved::Unread(why) => {
            return Err(idn_common::err::other(format!("the panel's key: {why}")));
        }
        // Set aside: it was no key.
        Saved::Damaged(why) => {
            idn_open_protocol::log::log(&format!(
                "the panel's key: {why}; a new key and certificate are made: clients that pinned the old one must trust the new one"
            ));
            None
        }
    };
    let key_der = match saved {
        Some(k) => k,
        None => {
            let kp = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)
                .map_err(io::Error::other)?;
            let der = kp.serialize_der();
            // The old key's certificate first: left beside a new key it would be served.
            match std::fs::remove_file(&crt_path) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => {
                    return Err(idn_common::err::other(format!(
                        "{}: {e}",
                        crt_path.display()
                    )));
                }
                _ => {}
            }
            idn_common::fsutil::write_private(&key_path, &der)?;
            der
        }
    };
    let cert = match std::fs::read(&crt_path) {
        Ok(c) => c,
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            return Err(idn_common::err::other(format!(
                "the panel's certificate {}: {e}; left in place",
                crt_path.display()
            )));
        }
        Err(_) => {
            let kp = rcgen::KeyPair::try_from(key_der.as_slice()).map_err(io::Error::other)?;
            let host = idn_open_protocol::discovery::hostname().to_lowercase();
            let mut p = rcgen::CertificateParams::new(vec![
                host.clone(),
                format!("{host}.local"),
                "localhost".to_owned(),
            ])
            .map_err(io::Error::other)?;
            p.distinguished_name = rcgen::DistinguishedName::new();
            p.distinguished_name.push(rcgen::DnType::CommonName, name);
            p.not_before = rcgen::date_time_ymd(2026, 1, 1);
            p.not_after = rcgen::date_time_ymd(2046, 1, 1);
            let c = p.self_signed(&kp).map_err(io::Error::other)?.der().to_vec();
            idn_common::fsutil::write_private(&crt_path, &c)?;
            c
        }
    };
    let fp = idn_common::hex::hex_upper_colons(&idn_open_protocol::hash::sha256(&cert));
    Ok((cert, key_der, fp))
}

/// A Host header a page open to the network without a password may answer (DNS
/// rebinding: a web site whose name was pointed at this machine's address would be its
/// own origin to the browser, and read the page and its pictures):
/// an address, `localhost`, a `.local` name, a name with no dots, this
/// machine's name in one of the system's search domains (`/etc/resolv.conf`; not any
/// domain: `booth.attacker.example` passed for a machine named `booth`),
/// or a name listed in `IDN_VIEW_HOSTS` (comma-separated).
pub fn lan_host_ok(host: Option<&str>) -> bool {
    let Some(h) = host.map(|h| h.trim().to_ascii_lowercase()) else {
        return false;
    };
    let (name, _) = split_host(&h);
    // In brackets: an IPv6 address only.
    if h.starts_with('[') {
        return name.parse::<std::net::Ipv6Addr>().is_ok();
    }
    let name = name.trim_end_matches('.');
    if name.parse::<std::net::IpAddr>().is_ok()
        || is_loopback_host(name)
        || !name.contains('.')
        || name.ends_with(".local")
    {
        return true;
    }
    let me = idn_open_protocol::discovery::hostname().to_ascii_lowercase();
    if let Some(domain) = name
        .strip_prefix(me.as_str())
        .and_then(|r| r.strip_prefix('.'))
        && search_domains().iter().any(|d| d == domain)
    {
        return true;
    }
    idn_common::switches::value("IDN_VIEW_HOSTS")
        .unwrap_or_default()
        .split(',')
        .any(|n| n.trim().trim_end_matches('.').eq_ignore_ascii_case(name))
}

/// The system's DNS search domains (`search` and `domain` in `/etc/resolv.conf`),
/// lowercase; none elsewhere.
fn search_domains() -> Vec<String> {
    std::fs::read_to_string("/etc/resolv.conf")
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            matches!(w.next(), Some("search" | "domain")).then(|| {
                w.map(|d| d.trim_end_matches('.').to_ascii_lowercase())
                    .collect::<Vec<_>>()
            })
        })
        .flatten()
        .collect()
}

/// A Host header naming this machine's loopback ([`is_loopback_name`]) at `port`.
pub fn loopback_host(host: Option<&str>, port: u16) -> bool {
    host.map(split_host)
        .is_some_and(|(name, p)| p == Some(port) && is_loopback_host(name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_common::testing::TempDir;

    /// The panel's certificate is made once. A key that can't be read stops it, nothing
    /// changed; one that is damaged is set aside and a new one made.
    #[test]
    fn a_panel_key_is_only_made_anew_when_it_is_gone_or_damaged() {
        let d = TempDir::new("panel-key");
        let (key, crt) = (d.join("panel-p256.key"), d.join("panel-p256.crt"));
        let first = panel_cert(&d, "test").unwrap();
        assert_eq!(panel_cert(&d, "test").unwrap(), first, "kept");
        // Can't be read (a folder in its place: true for root too).
        let away = d.join("away");
        std::fs::rename(&key, &away).unwrap();
        std::fs::create_dir(&key).unwrap();
        assert!(panel_cert(&d, "test").is_err());
        assert!(key.is_dir());
        assert_eq!(std::fs::read(&crt).unwrap(), first.0);
        std::fs::remove_dir(&key).unwrap();
        std::fs::rename(&away, &key).unwrap();
        assert_eq!(panel_cert(&d, "test").unwrap(), first, "the same again");
        // Damaged.
        std::fs::write(&key, b"not a key").unwrap();
        let second = panel_cert(&d, "test").unwrap();
        assert_ne!(second.2, first.2);
        let aside = std::fs::read_dir(&*d).unwrap().flatten().any(|f| {
            f.file_name()
                .to_string_lossy()
                .starts_with("panel-p256.key.bad-")
        });
        assert!(aside, "the damaged key kept aside");
        assert_eq!(panel_cert(&d, "test").unwrap(), second);
    }
}
