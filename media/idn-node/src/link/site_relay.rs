//! The site link's relay (idn-node.md §N.14.2): `idn link connect`, run by this Node for a
//! remote site, hands its site link and its campus's trust connections to the Node on
//! loopback; each goes on as a stream on the machine link to the Site Manager (the
//! site's one door), which hands it to the gateway or the authority.

use crate::link::handle::LinkHandle;
use idn_link::stream::Class;
use idn_open_protocol::link::{Handoff, SITE_MEDIA, SITE_TRUST, handoff_token};
use std::io;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::io::AsyncWriteExt;

/// A hand-off's first line is read within this.
const LINE_WAIT: Duration = Duration::from_secs(5);

/// The relay, listening while it is kept.
pub struct SiteLinkRelay {
    /// Where `idn link` reaches it (`IDN_SITE_LINK_RELAY`).
    pub addr: SocketAddr,
    /// The secret it asks for (`IDN_SITE_LINK_TOKEN`).
    pub token: String,
    task: tokio::task::JoinHandle<()>,
}

impl SiteLinkRelay {
    /// Listens on loopback (a free port), on the link's runtime.
    pub fn start(link: LinkHandle) -> io::Result<SiteLinkRelay> {
        let l = std::net::TcpListener::bind(("127.0.0.1", 0))?;
        l.set_nonblocking(true)?;
        let addr = l.local_addr()?;
        let token = handoff_token();
        let rt = crate::link::client::runtime();
        let l = {
            let _g = rt.enter();
            tokio::net::TcpListener::from_std(l)?
        };
        let want = token.clone();
        let task = rt.spawn(async move {
            loop {
                let (tcp, from) = match l.accept().await {
                    Ok(a) => a,
                    Err(_) => {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        continue;
                    }
                };
                if !from.ip().is_loopback() {
                    continue;
                }
                let (link, want) = (link.clone(), want.clone());
                tokio::spawn(async move {
                    if let Err(e) = relay(tcp, link, &want).await {
                        idn_open_protocol::log::log(&format!("site link relay: {e}"));
                    }
                });
            }
        });
        Ok(SiteLinkRelay { addr, token, task })
    }
}

impl Drop for SiteLinkRelay {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Whether hand-off `h` is taken: it knows the secret `want`, and is for one of the site
/// link's two services (no other of the site's is reached this way).
fn admit(h: &Handoff, want: &str) -> io::Result<()> {
    if h.token_is(want) && matches!(h.service.as_str(), SITE_MEDIA | SITE_TRUST) {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        "a hand-off refused: not ours",
    ))
}

/// One hand-off: its first line checked, then its bytes on a stream of the link.
async fn relay(tcp: tokio::net::TcpStream, link: LinkHandle, want: &str) -> io::Result<()> {
    let _ = tcp.set_nodelay(true);
    let mut tcp = tokio::io::BufReader::new(tcp);
    let h = Handoff::read_async(&mut tcp, LINE_WAIT).await?;
    admit(&h, want)?;
    let mut stream = link.open_stream(&h.service, Class::Normal).await?;
    // What came after the line, already read.
    stream.write_all(tcp.buffer()).await?;
    let mut tcp = tcp.into_inner();
    tokio::io::copy_bidirectional(&mut tcp, &mut stream).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A hand-off is taken with the relay's secret, for the site link's two services only.
    #[test]
    fn only_our_hand_offs_for_the_site_link_are_taken() {
        let want = handoff_token();
        let of = |token: &str, service: &str| Handoff {
            token: token.into(),
            service: service.into(),
            ..Default::default()
        };
        for service in [SITE_MEDIA, SITE_TRUST] {
            assert!(admit(&of(&want, service), &want).is_ok(), "{service}");
            let (longer, other) = (format!("{want}0"), handoff_token());
            for token in ["", &want[1..], longer.as_str(), other.as_str()] {
                let e = admit(&of(token, service), &want).unwrap_err();
                assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
                assert!(!e.to_string().contains(&want), "the secret isn't said");
            }
        }
        for service in ["", "site.media2", "remote.desktop"] {
            assert!(admit(&of(&want, service), &want).is_err(), "{service}");
        }
    }
}
