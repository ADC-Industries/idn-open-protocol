//! A door with no room now (idn-link.md §L.4.4): a QUIC connection the Site Manager's door
//! closed as busy ([`idn_nat::door::BUSY`]: its site's connections being set up at their
//! most), or refused (QUIC's `CONNECTION_REFUSED`: the door's handshakes at their most),
//! says nothing against the path. The machine tries QUIC again soon, a few times, and
//! doesn't count it as QUIC failing (no long wait, no "QUIC doesn't work here"); it stays
//! on the WebSocket meanwhile. Past those tries it counts as an ordinary failure.

use std::io;

/// How a QUIC attempt ended, for what comes next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Attempt {
    /// The door had no room: try again soon.
    Busy,
    /// Anything else: an ordinary failure.
    Failed,
}

/// Whether a QUIC connection's end is the door's "no room now": closed with
/// [`idn_nat::door::BUSY`], or refused by QUIC itself.
pub fn is_busy(e: &quinn::ConnectionError) -> bool {
    match e {
        quinn::ConnectionError::ApplicationClosed(c) => {
            c.error_code == quinn::VarInt::from_u32(idn_nat::door::BUSY)
        }
        quinn::ConnectionError::ConnectionClosed(c) => {
            c.error_code == quinn::TransportErrorCode::CONNECTION_REFUSED
        }
        _ => false,
    }
}

/// The QUIC connection's end inside `e`, if it carries one (as the link's transport
/// gives it, or as a stream's read or write does).
pub fn connection_error(e: &io::Error) -> Option<&quinn::ConnectionError> {
    let inner = e.get_ref()?;
    if let Some(c) = inner.downcast_ref::<quinn::ConnectionError>() {
        return Some(c);
    }
    match inner.downcast_ref::<quinn::ReadError>() {
        Some(quinn::ReadError::ConnectionLost(c)) => return Some(c),
        Some(_) => return None,
        None => {}
    }
    match inner.downcast_ref::<quinn::WriteError>() {
        Some(quinn::WriteError::ConnectionLost(c)) => Some(c),
        _ => None,
    }
}

/// How a QUIC attempt that ended with `e` counts.
pub fn classify(e: &io::Error) -> Attempt {
    match connection_error(e) {
        Some(c) if is_busy(c) => Attempt::Busy,
        _ => Attempt::Failed,
    }
}

/// `e` as an `io::Error` that keeps it, so [`classify`] can read it again.
pub fn io_error(e: quinn::ConnectionError) -> io::Error {
    let kind = match &e {
        quinn::ConnectionError::TimedOut => io::ErrorKind::TimedOut,
        quinn::ConnectionError::Reset => io::ErrorKind::ConnectionReset,
        quinn::ConnectionError::ApplicationClosed(_)
        | quinn::ConnectionError::ConnectionClosed(_) => io::ErrorKind::ConnectionRefused,
        _ => io::ErrorKind::Other,
    };
    io::Error::new(kind, e)
}

/// When a busy door is tried again, and the busy answers in a row: idn-nat's, shared with
/// the Voice client.
pub use idn_nat::upgrade::{Busy, BusyTimings};

#[cfg(test)]
mod tests {
    use super::*;

    fn app_close(code: u32) -> quinn::ConnectionError {
        quinn::ConnectionError::ApplicationClosed(quinn::ApplicationClose {
            error_code: quinn::VarInt::from_u32(code),
            reason: bytes::Bytes::from_static(b"busy: try again"),
        })
    }

    fn transport_close(code: quinn::TransportErrorCode) -> quinn::ConnectionError {
        quinn::ConnectionError::ConnectionClosed(quinn::ConnectionClose {
            error_code: code,
            frame_type: None,
            reason: bytes::Bytes::new(),
        })
    }

    #[test]
    fn a_busy_door_is_told_from_a_failure() {
        let busy = io_error(app_close(idn_nat::door::BUSY));
        assert_eq!(classify(&busy), Attempt::Busy);
        let refused = io_error(transport_close(
            quinn::TransportErrorCode::CONNECTION_REFUSED,
        ));
        assert_eq!(classify(&refused), Attempt::Busy);
        // Another close, another transport error, a time out, a plain error: failures.
        assert_eq!(classify(&io_error(app_close(0))), Attempt::Failed);
        assert_eq!(classify(&io_error(app_close(0x10))), Attempt::Failed);
        assert_eq!(
            classify(&io_error(transport_close(
                quinn::TransportErrorCode::PROTOCOL_VIOLATION
            ))),
            Attempt::Failed
        );
        assert_eq!(
            classify(&io_error(quinn::ConnectionError::TimedOut)),
            Attempt::Failed
        );
        assert_eq!(classify(&io::Error::other("busy")), Attempt::Failed);
        // Read off a stream of the connection: the same.
        let read: io::Error =
            quinn::ReadError::ConnectionLost(app_close(idn_nat::door::BUSY)).into();
        assert_eq!(classify(&read), Attempt::Busy);
        let write: io::Error =
            quinn::WriteError::ConnectionLost(app_close(idn_nat::door::BUSY)).into();
        assert_eq!(classify(&write), Attempt::Busy);
        let reset: io::Error = quinn::ReadError::Reset(quinn::VarInt::from_u32(0x11)).into();
        assert_eq!(classify(&reset), Attempt::Failed);
    }
}
