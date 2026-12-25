//! Media transports other than QUIC (spec chapter 6).

pub mod receiver;
pub mod tcp;
pub mod udp;

/// Turns on TCP keepalive: probes after `idle` without traffic, then every second, three
/// times, so a peer that vanished without closing (power loss, cable pull, sleep) is
/// noticed within about `idle` + 3 s instead of never (an idle connection otherwise
/// stays "open" forever).
#[doc(hidden)]
pub fn keepalive(s: &std::net::TcpStream, idle: std::time::Duration) {
    let ka = socket2::TcpKeepalive::new()
        .with_time(idle)
        .with_interval(std::time::Duration::from_secs(1));
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    let ka = ka.with_retries(3);
    let _ = socket2::SockRef::from(s).set_tcp_keepalive(&ka);
}

/// Gives a connection up once data sent on it has stayed unacknowledged for `t` (Linux
/// `TCP_USER_TIMEOUT`, as channel/1 does): keepalive sends no probes while data is in
/// flight, so a peer that vanished while this side kept writing small messages was noticed
/// only when the send buffer filled, or after TCP's retransmissions (about 15 minutes).
/// Elsewhere (Windows, macOS) nothing changes: keepalive and the write timeout only.
#[doc(hidden)]
pub fn user_timeout(s: &std::net::TcpStream, t: std::time::Duration) {
    #[cfg(target_os = "linux")]
    let _ = socket2::SockRef::from(s).set_tcp_user_timeout(Some(t));
    #[cfg(not(target_os = "linux"))]
    let _ = (s, t);
}

/// A control connection whose sent data (an input's reports and pings, a sender's reports)
/// stays unacknowledged this long is given up ([`user_timeout`]): keepalive sends no probes
/// while data is in flight, so a peer that vanished was noticed only when the send buffer
/// filled. About the 6 s keepalive gives an idle connection.
pub(crate) const CONTROL_USER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(6);

/// The full count of sequence number `seq`, which counts modulo `modulus` (a power of
/// two): the one nearest `base`, the highest seen so far, at most half the range behind
/// or ahead (UDP's 16-bit and multi-TCP's 24-bit numbers, §6.2, §6.3).
pub(crate) fn unwrap_seq(base: u64, seq: u64, modulus: u64) -> u64 {
    let cand = (base & !(modulus - 1)) | seq;
    if cand + modulus / 2 < base {
        cand + modulus
    } else if cand > base + modulus / 2 && cand >= modulus {
        cand - modulus
    } else {
        cand
    }
}

/// How long a write to a peer may block before the peer counts as gone: a receiver or
/// server that stops reading must not stall the thread (and the locks) writing to it.
#[doc(hidden)]
pub const WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Whether a read error is just the socket's read timeout expiring (try again), as
/// opposed to a dead connection. On Unix the timeout is `WouldBlock` (EAGAIN) and
/// `TimedOut` (ETIMEDOUT) means TCP keepalive or retransmission gave up: treating that as
/// "try again" hid dead peers. Windows reports the read timeout itself as `TimedOut`.
/// `Interrupted` (EINTR) is a try-again too: on Linux a read on a socket with a read
/// timeout is never restarted after a signal or a stop (a debugger stopping every thread,
/// SIGSTOP/SIGCONT), and taking it for a dead connection dropped trust sessions and the
/// pairings waiting on them under load.
#[doc(hidden)]
pub fn is_poll_timeout(e: &std::io::Error) -> bool {
    let k = e.kind();
    k == std::io::ErrorKind::WouldBlock
        || k == std::io::ErrorKind::Interrupted
        || (cfg!(windows) && k == std::io::ErrorKind::TimedOut)
}

/// Sends whole datagrams to `to` (see [`send_pieces`]).
pub(crate) fn send_batch(
    sock: &std::net::UdpSocket,
    to: std::net::SocketAddr,
    packets: &[Vec<u8>],
) -> std::io::Result<()> {
    send_pieces(sock, to, packets, |p| [&p[..]])
}

/// Sends one datagram to `to` for each of `packets`, made of the `N` pieces `pieces` gives
/// for it, one after the other: on Linux in batches of up to 64 per system call
/// (`sendmmsg`), the pieces gathered by the kernel, elsewhere one by one. A 1 MB video
/// message is about 800 packets, so this is ~13 calls instead of ~800. Partial sends are
/// retried from where they stopped; the first error is returned after trying the rest.
pub(crate) fn send_pieces<'a, P, const N: usize>(
    sock: &std::net::UdpSocket,
    to: std::net::SocketAddr,
    packets: &'a [P],
    pieces: impl Fn(&'a P) -> [&'a [u8]; N],
) -> std::io::Result<()> {
    let mut first_err = None;
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let addr = socket2::SockAddr::from(to);
        for chunk in packets.chunks(64) {
            // `N` iovecs a packet, in packet order; not moved once the headers below point
            // into them.
            let mut iov: Vec<[libc::iovec; N]> = chunk
                .iter()
                .map(|p| {
                    pieces(p).map(|s| libc::iovec {
                        iov_base: s.as_ptr() as *mut libc::c_void,
                        iov_len: s.len(),
                    })
                })
                .collect();
            let mut msgs: Vec<libc::mmsghdr> = iov
                .iter_mut()
                .map(|v| {
                    // SAFETY: a zeroed msghdr is valid; the fields set below point into
                    // `addr` and `iov`, which outlive the call.
                    let mut h: libc::mmsghdr = unsafe { std::mem::zeroed() };
                    h.msg_hdr.msg_name = addr.as_ptr() as *mut libc::c_void;
                    h.msg_hdr.msg_namelen = addr.len();
                    h.msg_hdr.msg_iov = v.as_mut_ptr();
                    h.msg_hdr.msg_iovlen = N as _;
                    h
                })
                .collect();
            let mut done = 0;
            while done < msgs.len() {
                // SAFETY: `msgs[done..]` are valid headers (see above); the pieces they
                // point to are borrowed for as long as `packets`, past the call.
                let n = unsafe {
                    libc::sendmmsg(
                        sock.as_raw_fd(),
                        msgs[done..].as_mut_ptr(),
                        (msgs.len() - done) as libc::c_uint,
                        0,
                    )
                };
                if n < 0 {
                    let e = std::io::Error::last_os_error();
                    if e.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    // This packet is lost (FEC or the next frame covers it): go on.
                    first_err.get_or_insert(e);
                    done += 1;
                } else {
                    done += n as usize;
                }
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        // No gathering send here: a datagram of several pieces is put together in one
        // reused buffer (no allocation per packet), one of a single piece goes as it is.
        let mut one = Vec::new();
        for p in packets {
            let parts = pieces(p);
            let d: &[u8] = if parts.iter().skip(1).all(|s| s.is_empty()) {
                parts.first().copied().unwrap_or_default()
            } else {
                one.clear();
                parts.iter().for_each(|s| one.extend_from_slice(s));
                &one
            };
            if let Err(e) = sock.send_to(d, to) {
                first_err.get_or_insert(e);
            }
        }
    }
    match first_err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}
