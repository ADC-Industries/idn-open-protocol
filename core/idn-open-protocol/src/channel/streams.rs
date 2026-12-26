//! A channel's streams: messages and replies read and written, requests and pushes
//! served, files offered, fetched and checked.

use super::*;
use crate::fetch::{Answer, Ask, Body, Described};

/// The `idn.` request types that are the application's to answer: the site's media
/// library's (§E.12.11), and the machine's offline desk's (idn-node.md §N.49). Every
/// other `idn.` type is this protocol's own.
const APPLICATION_IDN: [&str; 2] = ["idn.library.", "idn.desk."];

pub(super) fn check_type(kind: &str) -> io::Result<()> {
    let ok = !kind.is_empty()
        && kind.len() <= MAX_TYPE
        && kind
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b));
    if ok {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("bad message type {kind:?}: lowercase letters, digits, '.', '-', '_'"),
        ))
    }
}

pub(super) fn check_payload(p: &[u8]) -> io::Result<()> {
    if p.len() > MAX_PAYLOAD {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "payload over 16 MiB: send it as a file",
        ));
    }
    Ok(())
}

pub(super) fn header(op: u8, kind: &str, payload: &[u8]) -> Vec<u8> {
    let mut h = Vec::with_capacity(7 + kind.len() + payload.len());
    h.push(op);
    h.extend_from_slice(&(kind.len() as u16).to_le_bytes());
    h.extend_from_slice(kind.as_bytes());
    h.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    h.extend_from_slice(payload);
    h
}

/// Reads a stream header after its `op` byte: (type, payload).
pub(super) async fn read_message(rs: &mut Rx) -> io::Result<(String, Vec<u8>)> {
    use idn_common::err::invalid_data as bad;
    let mut n2 = [0u8; 2];
    rs.read_exact(&mut n2).await?;
    let tl = u16::from_le_bytes(n2) as usize;
    if tl == 0 || tl > MAX_TYPE {
        return Err(bad("bad type length"));
    }
    let mut t = vec![0u8; tl];
    rs.read_exact(&mut t).await?;
    let kind = String::from_utf8(t).map_err(|_| bad("type is not UTF-8"))?;
    check_type(&kind)?;
    let mut n4 = [0u8; 4];
    rs.read_exact(&mut n4).await?;
    let pl = u32::from_le_bytes(n4) as usize;
    if pl > MAX_PAYLOAD {
        return Err(bad("payload too large"));
    }
    let p = rs
        .read_len(pl)
        .await
        .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "the stream ended"))?;
    Ok((kind, p))
}

pub(super) async fn write_reply(s: &mut Tx, status: u8, body: &[u8]) -> io::Result<()> {
    let mut m = Vec::with_capacity(5 + body.len());
    m.push(status);
    m.extend_from_slice(&(body.len() as u32).to_le_bytes());
    m.extend_from_slice(body);
    s.write_all(&m).await?;
    Ok(())
}

pub(super) async fn read_reply(rs: &mut Rx) -> io::Result<(u8, Vec<u8>)> {
    let mut h = [0u8; 5];
    rs.read_exact(&mut h).await?;
    let len = u32::from_le_bytes(h[1..5].try_into().unwrap()) as usize;
    if len > MAX_PAYLOAD {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "reply too large",
        ));
    }
    let body = rs
        .read_len(len)
        .await
        .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "the stream ended"))?;
    Ok((h[0], body))
}

/// `f` within `limit`, else `TimedOut` naming `what` (a step of a transfer with nothing
/// moving for that long, §E.12.8).
pub(super) async fn within<T>(
    limit: Duration,
    what: &str,
    f: impl std::future::Future<Output = io::Result<T>>,
) -> io::Result<T> {
    tokio::time::timeout(limit, f).await.unwrap_or_else(|_| {
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("{what}: nothing moved for {} s", limit.as_secs()),
        ))
    })
}

/// The application's handler runs on a blocking thread (it may do file I/O or wait).
pub(super) async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> T + Send + 'static,
) -> io::Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|_| io::Error::other("handler failed"))
}

pub(super) async fn on_uni(mut rs: Rx, peer: Peer, ch: Weak<Channel>) -> io::Result<()> {
    let mut op = [0u8; 1];
    rs.read_exact(&mut op).await?;
    if op[0] != OP_MESSAGE {
        rs.stop(2);
        return Ok(());
    }
    let (kind, payload) = read_message(&mut rs).await?;
    let Some(ch) = ch.upgrade() else {
        return Ok(());
    };
    let h = ch.handler.clone();
    blocking(move || h.on_message(&peer, &kind, payload)).await
}

pub(super) async fn on_bi(
    mut send: Tx,
    mut rs: Rx,
    peer: Peer,
    ch: Weak<Channel>,
    conn: Wire,
) -> io::Result<()> {
    let mut op = [0u8; 1];
    rs.read_exact(&mut op).await?;
    let (kind, payload) = read_message(&mut rs).await?;
    let Some(ch) = ch.upgrade() else {
        return Ok(());
    };
    match op[0] {
        // A message over TCP, where every stream goes both ways (§E.12.8).
        OP_MESSAGE => {
            let h = ch.handler.clone();
            blocking(move || h.on_message(&peer, &kind, payload)).await?;
        }
        OP_REQUEST => {
            // (Under way while its handler runs: a long one isn't reaped as idle and its
            // answer lost.)
            let _busy = ch.transfer(&peer.fingerprint, &conn);
            let (status, body) = match kind.as_str() {
                "idn.status" => (ST_OK, ch.status_xml().into_bytes()),
                "idn.file.push" => on_push(&ch, &peer, &payload, conn).await,
                // The site's media library's requests (§E.12.11) and the machine's
                // offline desk's (idn-node.md §N.49) are the application's.
                k if k.starts_with("idn.") && !APPLICATION_IDN.iter().any(|p| k.starts_with(p)) => {
                    (ST_UNKNOWN, Vec::new())
                }
                _ => {
                    let h = ch.handler.clone();
                    let p = peer.clone();
                    match blocking(move || h.on_request(&p, &kind, payload)).await? {
                        Reply::Ok(b) => (ST_OK, b),
                        Reply::Error(e) => (ST_ERROR, e.into_bytes()),
                        Reply::Unknown => (ST_UNKNOWN, Vec::new()),
                        Reply::Refused => (ST_REFUSED, Vec::new()),
                    }
                }
            };
            write_reply(&mut send, status, &body).await?;
            let _ = send.finish().await;
        }
        OP_FETCH => {
            // (Under way: the connection isn't idle.)
            let _busy = ch.transfer(&peer.fingerprint, &conn);
            serve_fetch(&ch, &peer, send, rs, &payload).await?
        }
        _ => rs.stop(2),
    }
    Ok(())
}

/// A push offer (§E.12.5): the application accepts with a sink; then this device fetches
/// the file from the peer in the background.
/// The file is fetched back over the connection the offer came on (the offering
/// endpoint: a program's beside its machine's IDN Node), then the device's others.
pub(super) async fn on_push(
    ch: &Arc<Channel>,
    peer: &Peer,
    payload: &[u8],
    conn: Wire,
) -> (u8, Vec<u8>) {
    let Some(info) = Described::parse(payload).and_then(|f| checked(f, None)) else {
        return (ST_ERROR, b"bad offer".to_vec());
    };
    let (h, p, i) = (ch.handler.clone(), peer.clone(), info.clone());
    let Ok(Some(mut sink)) = blocking(move || h.on_push(&p, &i)).await else {
        return (ST_REFUSED, Vec::new());
    };
    let (ch2, peer2) = (Arc::downgrade(ch), peer.clone());
    tokio::task::spawn_blocking(move || {
        let Some(ch) = ch2.upgrade() else { return };
        let r = ch
            .fetch_via(
                Some(conn),
                &peer2.fingerprint,
                Wanted::offered(&info),
                &mut *sink,
                &mut |_, _| {},
            )
            .map(|_| ());
        ch.handler.on_received(&peer2, &info, r);
    });
    (ST_OK, Vec::new())
}

/// A file's description as it goes on the channel: `<idn_file …/>`.
pub(super) fn description(info: &FileInfo) -> String {
    Described {
        id: Some(info.id.clone()),
        name: info.name.clone(),
        size: info.size,
        version: info.version.clone(),
    }
    .to_element()
    .to_xml()
}

/// The file a peer described, known as `id` (none: the id it gives). `None` with no id, or
/// a name that isn't one a receiver may write under: never one that leaves its folder (an
/// absolute path, `..`, a backslash, a drive, NUL), whatever the handler does with it.
pub(super) fn checked(file: Described, id: Option<&str>) -> Option<FileInfo> {
    let name = file.name;
    if name.starts_with('/')
        || name.contains(['\\', '\0'])
        || (cfg!(windows) && name.contains(':'))
        || name.split('/').any(|p| p == "..")
    {
        return None;
    }
    Some(FileInfo {
        id: id.map(str::to_owned).or(file.id)?,
        name,
        size: file.size,
        version: file.version,
    })
}

pub(super) async fn serve_fetch(
    ch: &Arc<Channel>,
    peer: &Peer,
    mut send: Tx,
    mut rs: Rx,
    payload: &[u8],
) -> io::Result<()> {
    send.files_last(); // files go last (§E.12.5)
    let Some(ask) = Ask::parse(payload) else {
        return answer_end(&mut send, ST_ERROR, b"bad fetch").await;
    };
    let id = ask.id.clone();
    let path = ch
        .offers
        .lock_ok()
        .get(&id)
        .filter(|(_, at, _)| at.elapsed() < OFFER_LIFE)
        .map(|(p, _, ident)| (p.clone(), *ident));
    let (path, ident) = match path {
        Some((p, ident)) => (p, ident),
        None => {
            let (h, p, i) = (ch.handler.clone(), peer.clone(), id.clone());
            let token = ask.token.clone();
            match blocking(move || h.file(&p, &i, token.as_deref())).await? {
                Ok(Some(p)) => (p, None),
                Ok(None) => return answer_end(&mut send, ST_UNKNOWN, b"").await,
                // (Known but not served now: the fetcher hears why.)
                Err(why) => return answer_end(&mut send, ST_ERROR, why.as_bytes()).await,
            }
        }
    };
    // The application hears how it went: the box that fetched an offered file has it all,
    // or not (a sender's "sent").
    let r = serve_file(ch, peer, &mut send, &mut rs, &ask, path, ident).await;
    let served = match &r {
        Ok(size) => Served::Done { size: *size },
        Err(e) => Served::Failed(e.to_string()),
    };
    let (h, p) = (ch.handler.clone(), peer.clone());
    blocking(move || h.on_served(&p, &id, served)).await?;
    r.map(|_| ())
}

/// An answer that ends the stream (the fetcher's side is still open, §E.12.5).
async fn answer_end(send: &mut Tx, status: u8, body: &[u8]) -> io::Result<()> {
    write_reply(send, status, body).await?;
    send.finish().await
}

/// Serves the file at `path` (as identified when offered) as `ask` asks for it: its size once the
/// peer has read it to the end, else why not (an error answered to the peer included).
async fn serve_file(
    ch: &Arc<Channel>,
    peer: &Peer,
    send: &mut Tx,
    rs: &mut Rx,
    ask: &Ask,
    path: PathBuf,
    ident: Option<super::FileIdentity>,
) -> io::Result<u64> {
    async fn answer(send: &mut Tx, why: &str) -> io::Error {
        let _ = answer_end(send, ST_ERROR, why.as_bytes()).await;
        io::Error::other(why.to_owned())
    }
    let id = ask.id.as_str();
    let Ok(permit) = ch.serving.clone().try_acquire_owned() else {
        return Err(answer(send, "busy: too many transfers").await);
    };
    // Opened first, and the very file offered (its path was opened
    // again at the fetch, after a folder on the way could have become a link). On a
    // blocking thread: a slow disk or a NAS must not stall the runtime.
    let p2 = path.clone();
    let opened = blocking(move || {
        open_plain(&p2, std::fs::OpenOptions::new().read(true), false)
            .map(|f| super::is_identified(&f, ident).then_some(f))
    })
    .await?;
    let f = match opened {
        Ok(Some(f)) => f,
        Ok(None) => {
            return Err(answer(
                send,
                "the offered file isn't there any more: offer it again",
            )
            .await);
        }
        Err(e) => return Err(answer(send, &e.to_string()).await),
    };
    let (ch2, id2, path2) = (ch.clone(), id.to_owned(), path.clone());
    let info = match blocking(move || ch2.file_info(&id2, &path2)).await? {
        Ok(i) => i,
        Err(e) => return Err(answer(send, &e.to_string()).await),
    };
    let (status, from) = ask.start(info.size, &info.version);
    // Every step bounded by the stall limit while the transfer's turn is held: a fetcher
    // that stopped reading doesn't keep it (§E.12.8).
    let stall = ch.stall;
    let reply = description(&info);
    within(
        stall,
        "answering the fetch",
        write_reply(send, status, reply.as_bytes()),
    )
    .await?;
    let f = blocking(move || -> io::Result<std::fs::File> {
        let mut f = f;
        f.seek(io::SeekFrom::Start(from))?;
        Ok(f)
    })
    .await??;
    let mut left = info.size - from;
    let mut pace = Pace::default();
    // The file is read on a blocking thread, a megabyte at a time: a slow disk or a NAS
    // must not stall the runtime that also carries live video (the link's streams).
    let mut file = Some(f);
    while left > 0 {
        let want = (left as usize).min(READ_AHEAD);
        let mut f = file.take().expect("kept between reads");
        // (What went so far told on the same thread: the application's progress.)
        let (h, p, i) = (ch.handler.clone(), peer.clone(), id.to_owned());
        let (sent, size) = (info.size - left, info.size);
        let (f2, buf) = blocking(move || {
            if sent > from {
                h.on_served(&p, &i, Served::Progress { sent, size });
            }
            let mut buf = vec![0u8; want];
            let r = f.read_exact(&mut buf).map(|_| buf);
            (f, r)
        })
        .await?;
        file = Some(f2);
        let buf = buf?;
        for piece in buf.chunks(CHUNK) {
            ch.pace(&mut pace, &peer.fingerprint, piece.len() as u64)
                .await;
            within(stall, "sending the file", send.write_all(piece)).await?;
        }
        left -= want as u64;
    }
    let _ = within(stall, "ending the file", send.finish()).await;
    // Whole once the fetcher says so (§E.12.5), after it has checked the file and put it in
    // its place, which takes a while for a large one: waited for longer than a stall, and
    // without the transfer's turn, as nothing is left to send.
    drop(permit);
    within(
        FETCH_ANSWER_WAIT.max(stall),
        "the word that the file was taken",
        taken(send, rs, &peer.name, stall),
    )
    .await
    .map(|_| info.size)
}

/// The fetcher's side of a fetch's stream, open until it says that the file was taken
/// ([`Asking::taken`]). Let go of before that, whatever the reason, it is reset: a stream
/// merely dropped would end over QUIC, as an earlier version's does for a file it took
/// (§E.12.5).
struct Asking {
    send: Tx,
    /// The file was taken: the side ends, never reset.
    said: bool,
}

impl Asking {
    /// Tells the holder that the file was taken, checked and kept: one byte, then the end.
    /// Failing to say it changes nothing here: the file is kept.
    async fn taken(mut self, stall: Duration) {
        self.said = true;
        let send = &mut self.send;
        let word = async {
            send.write_all(&[0]).await?;
            send.finish().await
        };
        let sent = within(stall, "saying that the file was taken", word).await;
        // (A program that closes its channel right after the fetch doesn't cut the word off.)
        if sent.is_ok() {
            let _ = tokio::time::timeout(Duration::from_secs(5), self.send.delivered()).await;
        }
    }
}

impl Drop for Asking {
    fn drop(&mut self) {
        if !self.said {
            self.send.reset();
        }
    }
}

/// The file a fetch is for.
#[derive(Clone, Copy)]
pub(super) struct Wanted<'a> {
    /// Its id at the holder.
    id: &'a str,
    /// The site token of the user it is for, if one is named.
    token: Option<&'a str>,
    /// A push's offer (its size and version): the file fetched must be that one.
    offered: Option<&'a FileInfo>,
}

impl<'a> Wanted<'a> {
    /// File `id`, for the user of site token `token`.
    pub(super) fn file(id: &'a str, token: Option<&'a str>) -> Self {
        Wanted {
            id,
            token,
            offered: None,
        }
    }

    /// The very file a push offered.
    pub(super) fn offered(info: &'a FileInfo) -> Self {
        Wanted {
            id: &info.id,
            token: None,
            offered: Some(info),
        }
    }
}

pub(super) async fn fetch_into(
    conn: Wire,
    want: Wanted<'_>,
    sink: &mut dyn FileSink,
    progress: &mut dyn FnMut(u64, u64),
    stall: Duration,
) -> io::Result<FileInfo> {
    use idn_common::err::invalid_data as bad;
    let Wanted { id, token, offered } = want;
    let held = sink.held()?;
    let (offset, version) = held.clone().unzip();
    let ask = Ask {
        id: id.to_owned(),
        offset: offset.unwrap_or(0),
        version,
        token: token.map(str::to_owned),
    };
    // Every step bounded (§E.12.8): a holder that stops sending fails the fetch, which
    // resumes from what is held next time, rather than holding the caller for ever.
    let (send, mut recv) = within(stall, "opening the fetch", conn.open_bi()).await?;
    let mut asking = Asking { send, said: false };
    let msg = header(OP_FETCH, "idn.file", ask.to_xml().as_bytes());
    within(stall, "asking for the file", asking.send.write_all(&msg)).await?;
    // (The holder may first hash a file it hasn't served before: a longer wait.)
    let (status, body) = within(
        FETCH_ANSWER_WAIT.max(stall),
        "the holder's answer",
        read_reply(&mut recv),
    )
    .await?;
    let not_now = |why: &[u8]| io::Error::other(String::from_utf8_lossy(why).into_owned());
    let (file, from) = match ask.read_answer(status, &body, not_now)? {
        Answer::Bytes { file, from } => (file, from),
        Answer::Unusable(why) => {
            sink.restart()?;
            return Err(bad(why));
        }
    };
    // (Checked here only when the whole file comes in this transfer: the sink checks it all
    // once it is there.)
    let mut body = Body::after(&file, from);
    let info = checked(file, Some(id)).ok_or_else(|| bad("bad file description"))?;
    // A push: the file offered, not another (the offer's size was
    // checked for room and its version kept as the file's SHA-256, while the bytes
    // fetched followed the fetch's own description).
    if let Some(o) = offered
        && (o.size != info.size || o.version != info.version)
    {
        return Err(bad("the file fetched isn't the one offered"));
    }
    if held.is_none() || status == ST_CHANGED {
        sink.restart()?;
    }
    sink.begin(&info)?;
    let mut buf = vec![0u8; CHUNK];
    while body.left() > 0 {
        let Some(n) = within(stall, "receiving the file", recv.read(&mut buf)).await? else {
            return Err(fetch::cut_short());
        };
        body.take(&buf[..n])?;
        sink.write(&buf[..n])?;
        progress(body.have(), info.size);
    }
    // (To the stream's end: more bytes than said fail the fetch.)
    let end = tokio::time::timeout(Duration::from_secs(5), recv.read(&mut buf[..1])).await;
    if let Ok(Ok(Some(_))) = end {
        return Err(fetch::too_many());
    }
    if let Err(e) = body.whole() {
        sink.restart()?;
        return Err(e);
    }
    sink.finish(&info)?;
    // Only now, the file checked and in its place. (Said before the check, a file that
    // arrived damaged counted as delivered.)
    asking.taken(stall).await;
    Ok(info)
}

/// A file's SHA-256, opened as [`open_plain`] does (`ours`: this account's only).
pub(super) fn sha256_file(path: &Path, ours: bool) -> io::Result<String> {
    crate::hash::sha256_read_hex(open_plain(
        path,
        std::fs::OpenOptions::new().read(true),
        ours,
    )?)
}

pub(super) fn sanitize_field(k: &str) -> String {
    k.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .take(64)
        .collect()
}
