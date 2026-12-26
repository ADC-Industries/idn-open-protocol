//! A port taken at a start that isn't free yet: the program before still lets go of it, or
//! the network card has no address yet. Tried for a moment ([`WAIT`]), then the caller's
//! error as before. (One try each, a restart that was a little too quick, or a machine whose
//! network came up late, ran without its API until the next restart.)

use idn_common::backoff::Backoff;
use std::io;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

/// How long a start tries for a port.
const WAIT: Duration = Duration::from_secs(2);
/// Between two tries: the first wait and the longest.
const AGAIN: (Duration, Duration) = (Duration::from_millis(50), Duration::from_millis(250));

/// Whether a port that failed so may be free in a moment.
fn passing(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::AddrInUse | io::ErrorKind::AddrNotAvailable
    )
}

/// `bind`, again for [`WAIT`] at most while its port is in use or its address isn't there.
/// Blocks: not for a runtime's thread ([`tcp_soon`]).
pub(crate) fn bind_soon<T>(mut bind: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let until = Instant::now() + WAIT;
    let mut again = Backoff::new(AGAIN.0, AGAIN.1);
    loop {
        match bind() {
            Err(e) if passing(&e) && Instant::now() < until => std::thread::sleep(again.next()),
            r => return r,
        }
    }
}

/// A TCP listener on `addr`, as [`bind_soon`], for a task.
pub(crate) async fn tcp_soon(addr: SocketAddr) -> io::Result<tokio::net::TcpListener> {
    let until = Instant::now() + WAIT;
    let mut again = Backoff::new(AGAIN.0, AGAIN.1);
    loop {
        match tokio::net::TcpListener::bind(addr).await {
            Err(e) if passing(&e) && Instant::now() < until => {
                tokio::time::sleep(again.next()).await;
            }
            r => return r,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_port_let_go_a_moment_later_is_taken() {
        let mut left = 3;
        let got = bind_soon(|| {
            left -= 1;
            match left {
                0 => Ok("bound"),
                1 => Err(io::ErrorKind::AddrNotAvailable.into()),
                _ => Err(io::ErrorKind::AddrInUse.into()),
            }
        });
        assert_eq!(got.unwrap(), "bound");
        // Another failure isn't waited for.
        let mut tries = 0;
        let e = bind_soon(|| {
            tries += 1;
            Err::<(), _>(io::Error::from(io::ErrorKind::PermissionDenied))
        });
        assert_eq!(e.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(tries, 1);
    }
}
