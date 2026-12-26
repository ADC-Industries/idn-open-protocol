//! What crosses the link (idn-link.md §L.6): each item on a stream of its own, as `channel/1`'s
//! messages (§E.12.4) with an id and the sender's time, and an answer on the same stream
//! once the receiver has stored it (or, for a request, answered it).
//!
//! Item: `op` (u8), id (16 bytes), time (i64 LE, ms since 1970 at the sender), type
//! length (u16 LE) and type (UTF-8, at most 128 bytes), payload length (u32 LE, at most
//! 16 MiB) and payload. Answer: status (u8), length (u32 LE), payload.

use idn_common::code::Refusal;
use std::io;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// A message: stored, then passed on (idn-link.md §L.6.1).
pub const OP_MESSAGE: u8 = 1;
/// A request: the answer is the application's (idn-link.md §L.6.1).
pub const OP_REQUEST: u8 = 2;
/// A batch of values, a JSON array (idn-link.md §L.6.2).
pub const OP_VALUES: u8 = 3;
/// A file (stage 1: whole, up to the payload limit).
pub const OP_FILE: u8 = 4;
/// Keeps a WebSocket's path open (Cloudflare closes one idle for about 100 s); sent every
/// `ping_s` of the link's timings (idn-link.md §L.4.4).
pub const OP_PING: u8 = 9;
/// How long either side waits for the answer to its ping ([`OP_PING`]).
pub const PING_WAIT: std::time::Duration = std::time::Duration::from_secs(15);
/// The Node's hello after connecting (JSON: name, version).
pub const OP_HELLO: u8 = 10;
/// Joining with a token (idn-site-manager.md §SM.4.4).
pub const OP_JOIN: u8 = 11;
/// Settings from the Site Manager (JSON).
pub const OP_CONFIG: u8 = 12;
/// A remote-support screen stream the Node opens (idn-site-manager.md §SM.10.3): the first item carries the
/// session id as its payload, then each later item is one encoded picture; the stream
/// stays open until the session ends. Not stored.
pub const OP_SCREEN: u8 = 13;
/// The link itself (idn-link.md §L.4.4), a request answered on its stream: the Site Manager's QUIC
/// offer (`idn.link.offer`), the machine's address to punch towards (`idn.link.punch`)
/// and how its last QUIC attempt went (`idn.link.result`). JSON payloads.
pub const OP_LINK: u8 = 14;
/// A fetch of a large file from the other side (idn-link.md §L.9.2): its payload the
/// `<idn_fetch id=… offset=… version=…/>` of idn-extensions.md §E.12.5; the answer, then
/// `<idn_file size=… version=… name=…/>`'s bytes from `offset`. Not stored.
pub const OP_FETCH: u8 = 15;
/// A live stream to a service (idn-link.md §L.9.3): `kind` the service, the payload JSON;
/// once answered `ST_OK`, raw bytes both ways until either side ends it. Not stored.
pub const OP_STREAM: u8 = 16;

/// Stored (or answered) as asked.
pub const ST_OK: u8 = 0;
/// Failed; the payload says why: `{"error", "code"}` ([`refused`]), or a program's own
/// words.
pub const ST_ERROR: u8 = 1;
/// No one here handles this type.
pub const ST_UNKNOWN: u8 = 2;
/// Refused; the payload says why, as [`ST_ERROR`]'s.
pub const ST_REFUSED: u8 = 3;
/// Seen before (by id): already stored, nothing done again.
pub const ST_DUPLICATE: u8 = 4;
/// No answer in time (a request to an application that is away).
pub const ST_TIMEOUT: u8 = 5;
/// No room for it now (a large file offered, §L.9.2): the sender keeps it, and its copy of the
/// file, and offers it again later.
pub const ST_LATER: u8 = 6;

/// The longest type, bytes.
pub const MAX_TYPE: usize = 128;
/// The largest payload (an item's or an answer's), bytes.
pub const MAX_PAYLOAD: usize = 16 << 20;

/// One item on the link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    /// What it is: one of the `OP_` codes.
    pub op: u8,
    /// Its id, random, by which a receiver knows it has seen it before.
    pub id: [u8; 16],
    /// Milliseconds since 1970 when it was made, at its sender.
    pub time_ms: i64,
    /// Its type, as [`valid_kind`] allows.
    pub kind: String,
    /// Its payload, at most [`MAX_PAYLOAD`] bytes.
    pub payload: Vec<u8>,
}

impl Item {
    /// A new item with a fresh id, made now.
    pub fn new(op: u8, kind: &str, payload: Vec<u8>) -> Item {
        Item {
            op,
            id: idn_open_protocol::random::secure_random(),
            time_ms: now_ms(),
            kind: kind.to_owned(),
            payload,
        }
    }

    /// The id in hex.
    pub fn id_hex(&self) -> String {
        idn_common::hex::hex(&self.id)
    }
}

/// Milliseconds since 1970, as items and records carry them.
pub fn now_ms() -> i64 {
    idn_common::epoch::millis() as i64
}

use idn_common::err::invalid_data as bad;

/// A type only the Site Manager itself sends (idn-site-manager.md §SM.6: `idn.` is the protocol's, `remote.`
/// the remote support's, idn-site-manager.md §SM.10): refused from applications (the HTTP API's commands and
/// MQTT `cmd/`), which would otherwise update a machine, type on it or show its screen
/// without the role, the banner or the audit those need.
pub fn reserved_kind(k: &str) -> bool {
    k.starts_with("idn.") || k.starts_with("remote.")
}

/// Valid type: lower-case letters, digits, `.`, `-`, `_`; not empty; at most 128 bytes.
pub fn valid_kind(k: &str) -> bool {
    !k.is_empty()
        && k.len() <= MAX_TYPE
        && k.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
}

/// Writes an item; refused if its type or payload is too long.
pub async fn write_item(w: &mut (impl AsyncWrite + Unpin), it: &Item) -> io::Result<()> {
    if it.kind.len() > MAX_TYPE || it.payload.len() > MAX_PAYLOAD {
        return Err(bad("item too large"));
    }
    let mut b = Vec::with_capacity(32 + it.kind.len() + it.payload.len());
    b.push(it.op);
    b.extend_from_slice(&it.id);
    b.extend_from_slice(&it.time_ms.to_le_bytes());
    b.extend_from_slice(&(it.kind.len() as u16).to_le_bytes());
    b.extend_from_slice(it.kind.as_bytes());
    b.extend_from_slice(&(it.payload.len() as u32).to_le_bytes());
    b.extend_from_slice(&it.payload);
    w.write_all(&b).await?;
    w.flush().await
}

/// Reads an item, checking its type and payload lengths.
pub async fn read_item(r: &mut (impl AsyncRead + Unpin)) -> io::Result<Item> {
    let op = r.read_u8().await?;
    let mut id = [0u8; 16];
    r.read_exact(&mut id).await?;
    let time_ms = r.read_i64_le().await?;
    let tl = r.read_u16_le().await? as usize;
    if tl > MAX_TYPE {
        return Err(bad("type too long"));
    }
    let mut t = vec![0u8; tl];
    r.read_exact(&mut t).await?;
    let kind = String::from_utf8(t).map_err(|_| bad("type isn't text"))?;
    let pl = r.read_u32_le().await? as usize;
    if pl > MAX_PAYLOAD {
        return Err(bad("payload too large"));
    }
    // Grown as it comes, not made at the size claimed (a join link, before any token,
    // reserved 16 MB by saying so).
    let mut payload = Vec::with_capacity(pl.min(64 << 10));
    (&mut *r).take(pl as u64).read_to_end(&mut payload).await?;
    if payload.len() < pl {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "the item was cut short",
        ));
    }
    Ok(Item {
        op,
        id,
        time_ms,
        kind,
        payload,
    })
}

/// Writes the answer to an item, then closes the sending side.
pub async fn write_answer(
    w: &mut (impl AsyncWrite + Unpin),
    status: u8,
    payload: &[u8],
) -> io::Result<()> {
    if payload.len() > MAX_PAYLOAD {
        return Err(bad("answer too large"));
    }
    let mut b = Vec::with_capacity(5 + payload.len());
    b.push(status);
    b.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    b.extend_from_slice(payload);
    w.write_all(&b).await?;
    w.flush().await?;
    w.shutdown().await
}

/// An answer that says no: `status` and why, as its payload (`{"error", "code"}`,
/// [`Refusal::wire`]; [`Refusal::read`] reads it).
pub fn refused(status: u8, why: impl Into<Refusal>) -> (u8, Vec<u8>) {
    (status, why.into().wire())
}

/// Writes an answer that says no ([`refused`]), then closes the sending side.
pub async fn write_refusal(
    w: &mut (impl AsyncWrite + Unpin),
    status: u8,
    why: impl Into<Refusal>,
) -> io::Result<()> {
    let (status, payload) = refused(status, why);
    write_answer(w, status, &payload).await
}

/// Reads the answer to an item: its status and payload.
pub async fn read_answer(r: &mut (impl AsyncRead + Unpin)) -> io::Result<(u8, Vec<u8>)> {
    let status = r.read_u8().await?;
    let n = r.read_u32_le().await? as usize;
    if n > MAX_PAYLOAD {
        return Err(bad("answer too large"));
    }
    // Grown as it comes, as an item's payload is: a peer that claims 16 MB and stalls
    // doesn't pin that much per stream.
    let mut p = Vec::with_capacity(n.min(64 << 10));
    (&mut *r).take(n as u64).read_to_end(&mut p).await?;
    if p.len() < n {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "the answer was cut short",
        ));
    }
    Ok((status, p))
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_common::code::Code;

    #[tokio::test]
    async fn a_refusal_crosses_a_stream_with_its_code() {
        let (mut a, mut b) = tokio::io::duplex(1 << 10);
        let why = Code::TooLarge.why("batch too large");
        write_refusal(&mut a, ST_ERROR, why.clone()).await.unwrap();
        let (st, p) = read_answer(&mut b).await.unwrap();
        assert_eq!(st, ST_ERROR);
        assert_eq!(Refusal::read(&p, Code::Internal), why);
    }

    /// The numbers and layouts the specification gives (idn-link.md §L.6, §L.9 and
    /// idn-extensions.md §E.12.4), byte for byte: both ends writing and reading another
    /// number alike would still pass a round trip.
    #[tokio::test]
    async fn the_specified_bytes_are_the_ones_sent() {
        let ops = [
            OP_MESSAGE, OP_REQUEST, OP_JOIN, OP_LINK, OP_FETCH, OP_STREAM,
        ];
        assert_eq!(ops, [1, 2, 11, 14, 15, 16]);
        assert_eq!([ST_OK, ST_ERROR, ST_UNKNOWN, ST_REFUSED], [0, 1, 2, 3]);
        // An answer: status, length (4, LE), payload.
        let (mut a, mut b) = tokio::io::duplex(1 << 10);
        write_answer(&mut a, ST_REFUSED, b"no").await.unwrap();
        let mut sent = Vec::new();
        b.read_to_end(&mut sent).await.unwrap();
        assert_eq!(sent, [3, 2, 0, 0, 0, b'n', b'o']);
        // An item: the op first; after the id and the time (24 bytes) the type's length (2,
        // LE), the type, the payload's length (4, LE), the payload.
        let (mut a, mut b) = tokio::io::duplex(1 << 10);
        let it = Item::new(OP_REQUEST, "a.b", vec![0xAB; 0x0102]);
        write_item(&mut a, &it).await.unwrap();
        drop(a);
        let mut sent = Vec::new();
        b.read_to_end(&mut sent).await.unwrap();
        assert_eq!(sent[0], 2);
        let tail = &sent[1 + 24..];
        assert_eq!(tail[..9], [3, 0, b'a', b'.', b'b', 0x02, 0x01, 0, 0]);
        assert_eq!(tail[9..], [0xAB; 0x0102]);
    }

    #[tokio::test]
    async fn items_and_answers_cross_a_stream() {
        let (mut a, mut b) = tokio::io::duplex(1 << 20);
        let it = Item::new(OP_MESSAGE, "batch.ticket", b"{\"n\":1}".to_vec());
        write_item(&mut a, &it).await.unwrap();
        assert_eq!(read_item(&mut b).await.unwrap(), it);
        write_answer(&mut b, ST_OK, b"").await.unwrap();
        assert_eq!(read_answer(&mut a).await.unwrap(), (ST_OK, vec![]));
        // An answer cut short is an error, not a short payload.
        let (mut c, mut d) = tokio::io::duplex(1 << 10);
        let mut head = vec![ST_OK];
        head.extend_from_slice(&10u32.to_le_bytes());
        head.extend_from_slice(b"abc");
        c.write_all(&head).await.unwrap();
        drop(c);
        let e = read_answer(&mut d).await.unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof);
        assert!(valid_kind("plant.silo-levels_2"));
        assert!(!valid_kind("Plant.Silo") && !valid_kind("") && !valid_kind(&"a".repeat(129)));
    }
}
