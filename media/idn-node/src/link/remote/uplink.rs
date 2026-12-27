//! The ways up to the Site Manager ([`Uplink`]): what a request's answer, its screen and the
//! machine's messages go by.

use super::*;
use tokio::io::AsyncWriteExt;

/// Where a remote-support request came from, and where its answer, its screen and the
/// machine's audit records go (idn-site-manager.md §SM.10.7).
#[derive(Clone)]
pub enum Uplink {
    /// The link to the Site Manager (idn-link.md).
    Link(LinkClient),
    /// The site's trust connection, for a machine that joined on the LAN (the Node's
    /// membership, idn-node.md §N.11.2).
    Trust(Arc<idn_open_protocol::trust::Enrollment>),
}

impl Uplink {
    /// The site's `remote.unattended` as it reaches the machine this way: pushed over the
    /// link (`remote_unattended`, held by `remote`), or the site's options on the LAN (the
    /// machine's own option over the site's; off when unset).
    pub(super) fn unattended(&self, remote: &Remote) -> bool {
        match self {
            Uplink::Link(_) => remote.unattended(),
            Uplink::Trust(e) => e
                .options()
                .for_device(&e.fingerprint())
                .bool(REMOTE_UNATTENDED_OPTION)
                .unwrap_or(false),
        }
    }

    /// Sends the machine's message (`audit.remote`, `audit.chat`) to the Site Manager: in
    /// the link's outbox, or on the trust connection when connected.
    /// One over [`MAX_REMOTE_PAYLOAD`] as it travels isn't sent, either way (a trust
    /// message over its cap closes the connection), and is logged.
    pub(super) fn send(&self, kind: &'static str, payload: Vec<u8>) {
        let size = remote_payload_size(&String::from_utf8_lossy(&payload));
        if size > MAX_REMOTE_PAYLOAD {
            idn_open_protocol::log::log(&format!(
                "remote: a {kind} message too large to send ({} KiB; at most {} KiB)",
                size.div_ceil(1024),
                MAX_REMOTE_PAYLOAD >> 10
            ));
            return;
        }
        let me = self.clone();
        crate::link::client::runtime().spawn(async move {
            let _ = tokio::task::spawn_blocking(move || match me {
                Uplink::Link(node) => {
                    let _ = node.send(kind, payload);
                }
                Uplink::Trust(e) => e.send_node_message(kind, &String::from_utf8_lossy(&payload)),
            })
            .await;
        });
    }

    /// Opens the session's screen stream: a link stream (`OP_SCREEN`, its first item the
    /// session id), or a dedicated trust stream (its first message `<idn_screen
    /// session="…"/>`).
    pub(super) async fn open_screen(&self, session: &str) -> io::Result<ScreenWriter> {
        match self {
            Uplink::Link(node) => {
                let (s, r) = node.open_screen(session).await?;
                Ok(ScreenWriter::Link(s, r))
            }
            Uplink::Trust(e) => {
                let (e, first) = (
                    e.clone(),
                    idn_open_protocol::xml::Element::new("idn_screen")
                        .with_attr("session", session),
                );
                let s = tokio::task::spawn_blocking(move || e.open_stream(&first))
                    .await
                    .map_err(io::Error::other)??;
                s.set_nonblocking(true)?;
                Ok(ScreenWriter::Trust(tokio::net::TcpStream::from_std(s)?))
            }
        }
    }
}

/// The site option turning unattended remote support on (idn-site-manager.md §SM.10.2),
/// as machines on the LAN read it from the site's options.
pub const REMOTE_UNATTENDED_OPTION: &str = idn_open_protocol::remote::UNATTENDED_OPTION;

/// A screen session's stream up to the Site Manager, either way ([`Uplink`]): picture
/// records written to it, the same both ways.
pub(super) enum ScreenWriter {
    /// The stream's sending side, and its receiving side kept open while it is used.
    Link(
        crate::link::transport::Send,
        #[allow(dead_code)] crate::link::transport::Recv,
    ),
    Trust(tokio::net::TcpStream),
}

impl ScreenWriter {
    pub(super) async fn write(&mut self, buf: &[u8]) -> io::Result<()> {
        match self {
            ScreenWriter::Link(s, _) => {
                s.write_all(buf).await?;
                s.flush().await
            }
            ScreenWriter::Trust(s) => {
                s.write_all(buf).await?;
                s.flush().await
            }
        }
    }

    pub(super) async fn finish(&mut self) {
        let _ = match self {
            ScreenWriter::Link(s, _) => s.shutdown().await,
            ScreenWriter::Trust(s) => s.shutdown().await,
        };
    }
}

/// One picture record (idn-node.md §N.48.1): a keyframe flag (1 byte), the machine's
/// timestamp (8, LE), the H.264's length (4, LE), the H.264.
pub fn picture_record(keyframe: bool, pts_ms: i64, data: &[u8]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(13 + data.len());
    buf.push(keyframe as u8);
    buf.extend_from_slice(&pts_ms.to_le_bytes());
    buf.extend_from_slice(&(data.len() as u32).to_le_bytes());
    buf.extend_from_slice(data);
    buf
}

/// The answer to a remote-support request over the trust connection (`id`: its
/// `idn_node_set`'s): the link's status and payload inside `<remote>`.
pub fn trust_answer(id: &str, status: u8, payload: &[u8]) -> idn_open_protocol::xml::Element {
    idn_open_protocol::xml::Element::new("idn_node_set_result")
        .with_attr("id", id)
        .with_attr("ok", "true")
        .with_child(
            idn_open_protocol::xml::Element::new("remote")
                .with_attr("status", &status.to_string())
                .with_text(&String::from_utf8_lossy(payload)),
        )
}
