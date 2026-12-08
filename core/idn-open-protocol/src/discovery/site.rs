//! The IDN Site Manager on mDNS (spec/extensions/idn-node.md §N.11.4): announced as
//! `_idn-site._tcp.local` so that a new IDN Node finds its site with no address typed in.
//! One instance of the shared DNS-SD announcer ([`super::service`]), its TXT the site CA.

use super::service::{Instance, ServiceAnnouncer};
use std::io;
use std::net::Ipv4Addr;
use std::time::Duration;

/// The service type.
pub const SITE_SERVICE: &str = "_idn-site._tcp.local";

/// The service type announced and looked for: `IDN_SITE_SERVICE` when set (tests: a name
/// of their own, so that no real IDN Node on the LAN finds and joins a test's site), else
/// [`SITE_SERVICE`].
pub fn site_service() -> String {
    idn_common::switches::value("IDN_SITE_SERVICE")
        .filter(|v| v.starts_with('_') && v.ends_with("._tcp.local") && v.len() < 64)
        .unwrap_or_else(|| SITE_SERVICE.to_owned())
}

/// A Site Manager found on the network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiteInfo {
    /// Its instance name (the host's name).
    pub name: String,
    /// Where its Discovery Server listens: address...
    pub addr: Ipv4Addr,
    /// ...and port.
    pub port: u16,
    /// The site CA's fingerprint, from the TXT record.
    pub ca: String,
}

impl SiteInfo {
    /// `address:port`, as a Discovery Server setting.
    pub fn server(&self) -> String {
        format!("{}:{}", self.addr, self.port)
    }
}

/// Announces the Site Manager until dropped (a goodbye then withdraws it).
pub struct SiteAnnouncer {
    _inner: ServiceAnnouncer,
}

impl SiteAnnouncer {
    /// Announces the Discovery Server at `port` with the site CA `ca` (fingerprint), on
    /// every multicast-capable interface, and answers queries for it.
    pub fn start(port: u16, ca: &str) -> io::Result<Self> {
        Self::start_as(&site_service(), port, ca)
    }

    /// As [`SiteAnnouncer::start`], under the service type `service` (tests: one of their
    /// own, that only their Node looks for, through `IDN_SITE_SERVICE`).
    pub fn start_as(service: &str, port: u16, ca: &str) -> io::Result<Self> {
        let inner = ServiceAnnouncer::start(service)?;
        inner.set_instances(vec![Instance {
            name: super::hostname(),
            port,
            txt: vec![b"v=1".to_vec(), format!("ca={ca}").into_bytes()],
        }]);
        Ok(SiteAnnouncer { _inner: inner })
    }
}

/// The Site Managers that answer within `timeout`.
pub fn find_sites(timeout: Duration) -> Vec<SiteInfo> {
    super::service::find(&site_service(), timeout)
        .into_iter()
        .map(|f| SiteInfo {
            ca: f
                .txt
                .iter()
                .find_map(|t| t.strip_prefix("ca="))
                .unwrap_or_default()
                .to_owned(),
            name: f.instance,
            addr: f.addr,
            port: f.port,
        })
        .collect()
}
