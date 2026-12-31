//! QUIC media transport (spec chapters 2 and 4), on quinn with the NDI stub crypto
//! (`ndi_crypto.rs`), and the shared runtime quinn runs on.

pub mod client;
mod ndi_crypto;
pub mod server;
pub mod stub;
pub(crate) mod window;
pub mod wire;

use std::io;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

/// What a receiver lets one media stream have on the way to it and not yet read (its
/// flow-control window): the most of the pictures the sender's QUIC holds at a time.
pub(crate) const STREAM_WINDOW: u32 = 2 << 20;

/// How long [`bind_udp`] tries a port that is taken, and how often.
const BIND_FOR: Duration = Duration::from_secs(1);
const BIND_EVERY: Duration = Duration::from_millis(50);

/// A UDP socket on the port given. One still taken is tried again for a second: an endpoint
/// closed just before holds its socket until its last connections have ended, and whoever
/// opened the same port again at once went without it.
pub(crate) fn bind_udp(on: Ipv4Addr, port: u16) -> io::Result<UdpSocket> {
    let end = Instant::now() + BIND_FOR;
    loop {
        match UdpSocket::bind((on, port)) {
            Err(e) if e.kind() == io::ErrorKind::AddrInUse && Instant::now() < end => {
                std::thread::sleep(BIND_EVERY);
            }
            r => return r,
        }
    }
}

/// Room asked for what arrives in bursts (a 4K picture): what doesn't fit is lost, sent
/// again a round trip later, and taken for congestion by the sender.
const RECV_BUFFER: usize = 8 << 20;

/// The socket of a QUIC endpoint that receives media, on `addr`; port 0: the next free one
/// of IDN's media range (senders connect in to it: a firewall rule names the range).
pub(crate) fn media_socket(addr: SocketAddr) -> io::Result<UdpSocket> {
    let sock = if addr.port() == 0 {
        idn_common::ports::media_udp(addr.ip())?
    } else {
        UdpSocket::bind(addr)?
    };
    room_for_bursts(&sock);
    Ok(sock)
}

/// Asks for the large receive buffer (the system may give less). The send buffer stays the
/// system's own: in a large one, media QUIC had sent waited behind a slow hop near this
/// machine, seconds of it, where the sender's rules no longer saw it.
pub(crate) fn room_for_bursts(sock: &UdpSocket) {
    let _ = socket2::SockRef::from(sock).set_recv_buffer_size(RECV_BUFFER);
}

/// The small private tokio runtime quinn runs on, for both the NDI QUIC profile and
/// secure QUIC (`squic`). The rest of the crate is thread-based and uses blocking and
/// channel interfaces on top. (Public for the setup checker, `idn-doctor`.)
#[doc(hidden)]
pub fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    RT.get_or_init(|| {
        idn_common::runtime::Builder::workers(2)
            .name("idn-quic")
            .build()
            .expect("tokio runtime")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A socket media arrives on has at least a plain one's receive buffer, and a plain
    /// one's send buffer.
    #[test]
    fn a_media_socket_has_a_large_receive_buffer() {
        let plain = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let media = media_socket((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
        let (plain, media) = (
            socket2::SockRef::from(&plain),
            socket2::SockRef::from(&media),
        );
        assert!(media.recv_buffer_size().unwrap() >= plain.recv_buffer_size().unwrap());
        assert_eq!(
            media.send_buffer_size().unwrap(),
            plain.send_buffer_size().unwrap()
        );
    }

    /// A port let go shortly after is still had; one that stays taken is an error.
    #[test]
    fn a_port_let_go_a_moment_later_is_had() {
        let held = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = held.local_addr().unwrap().port();
        let e = bind_udp(Ipv4Addr::LOCALHOST, port).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AddrInUse);
        let letting_go = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            drop(held);
        });
        let s = bind_udp(Ipv4Addr::LOCALHOST, port).unwrap();
        assert_eq!(s.local_addr().unwrap().port(), port);
        letting_go.join().unwrap();
    }
}
