//! A port taken at a start that isn't free yet: tried for a moment, then the caller's error
//! as before ([`idn_common::soon`]; [`tcp_soon`] for a task).

use idn_common::backoff::Backoff;
pub(crate) use idn_common::soon::bind_soon;
use idn_common::soon::{AGAIN, WAIT, passing};
use std::io;
use std::net::SocketAddr;
use std::time::Instant;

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
