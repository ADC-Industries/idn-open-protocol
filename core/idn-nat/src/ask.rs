//! Asking over UDP: a request sent, and sent again while no answer has come.

use std::io;
use std::net::SocketAddr;
use std::time::Duration;

/// Sends with `send` at each of `resend` (from the start) until `answer` ends, all within
/// `within`; then `TimedOut`, naming `server`. `answer` reads what comes and ends with the
/// answer, whatever it takes for one; it is kept across the sends, so nothing it read is
/// lost. An error of either ends it.
pub(crate) async fn ask<T, S>(
    server: SocketAddr,
    resend: &[Duration],
    within: Duration,
    send: impl Fn() -> S,
    answer: impl Future<Output = io::Result<T>>,
) -> io::Result<T>
where
    S: Future<Output = io::Result<()>>,
{
    let start = tokio::time::Instant::now();
    let deadline = start + within;
    // Collected, not a lazy iterator: one held across the awaits below made the future not
    // `Send` for every lifetime.
    let mut next: std::collections::VecDeque<tokio::time::Instant> =
        resend.iter().map(|d| start + *d).collect();
    let mut answer = std::pin::pin!(answer);
    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("no answer from {server}"),
            ));
        }
        if next.front().is_some_and(|at| *at <= now) {
            next.pop_front();
            send().await?;
            continue;
        }
        let until = next.front().copied().unwrap_or(deadline).min(deadline);
        tokio::select! {
            r = &mut answer => return r,
            _ = tokio::time::sleep_until(until) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    const RESEND: [Duration; 3] = [
        Duration::ZERO,
        Duration::from_millis(20),
        Duration::from_millis(40),
    ];

    #[tokio::test]
    async fn asked_again_until_answered_or_late() {
        let server: SocketAddr = "192.0.2.1:9".parse().unwrap();
        let sent = AtomicU32::new(0);
        let send = || {
            sent.fetch_add(1, Ordering::Relaxed);
            async { io::Result::Ok(()) }
        };
        // Answered after the second send.
        let answer = async {
            while sent.load(Ordering::Relaxed) < 2 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            Ok(7)
        };
        let r = ask(server, &RESEND, Duration::from_secs(5), send, answer).await;
        assert_eq!(r.unwrap(), 7);
        assert!(sent.load(Ordering::Relaxed) >= 2);
        // Never answered: each send made, then too late.
        sent.store(0, Ordering::Relaxed);
        let never = std::future::pending::<io::Result<()>>();
        let e = ask(server, &RESEND, Duration::from_millis(150), send, never).await;
        assert_eq!(e.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert_eq!(sent.load(Ordering::Relaxed), 3);
        // A failed send ends it.
        let refused =
            || async { io::Result::<()>::Err(io::Error::from(io::ErrorKind::ConnectionRefused)) };
        let never = std::future::pending::<io::Result<()>>();
        let e = ask(server, &RESEND, Duration::from_secs(5), refused, never).await;
        assert_eq!(e.unwrap_err().kind(), io::ErrorKind::ConnectionRefused);
    }
}
