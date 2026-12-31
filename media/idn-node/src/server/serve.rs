//! One program's connection to the Node (§N.4): its hello, its requests, until it goes.

use super::*;
use idn_open_protocol::node::MAX_MESSAGE;

/// What a program sent: a message, or one over [`MAX_MESSAGE`] (read through and let go
/// of), with the `id` its start names (`"0"` none, as a request without one is answered).
enum Got {
    Message(Element),
    Over { id: String, bytes: usize },
}

/// Of a message over the limit, this much of its start is looked at for its `id`.
const HEAD: usize = 4096;

/// The program's next message, as [`wire::read`] reads it (`None`: the stream ended
/// cleanly); one over [`MAX_MESSAGE`] is read through, so the connection goes on.
async fn next<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<Option<Got>> {
    use tokio::io::AsyncReadExt as _;
    let mut len = [0u8; 4];
    match r.read_exact(&mut len).await {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let n = u32::from_le_bytes(len) as usize;
    if n <= MAX_MESSAGE {
        let mut whole = tokio::io::AsyncReadExt::chain(&len[..], &mut *r);
        return Ok(wire::read(&mut whole).await?.map(Got::Message));
    }
    let mut head = vec![0u8; HEAD];
    r.read_exact(&mut head).await?;
    let rest = (n - HEAD) as u64;
    let gone = tokio::io::copy(
        &mut tokio::io::AsyncReadExt::take(&mut *r, rest),
        &mut tokio::io::sink(),
    )
    .await?;
    if gone < rest {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "IDN Node message cut short",
        ));
    }
    Ok(Some(Got::Over {
        id: id_in(&head),
        bytes: n,
    }))
}

/// The `id` attribute of the element a message's start opens (`"0"`: none there).
fn id_in(head: &[u8]) -> String {
    let s = String::from_utf8_lossy(head);
    let tag = s.split('>').next().unwrap_or("");
    for q in ['"', '\''] {
        for sp in [' ', '\t', '\n', '\r'] {
            let pat = format!("{sp}id={q}");
            let Some(at) = tag.find(&pat) else { continue };
            let rest = &tag[at + pat.len()..];
            if let Some(end) = rest.find(q) {
                let id = &rest[..end];
                if id.len() <= 64 && !id.contains(['<', '&']) {
                    return id.to_owned();
                }
            }
        }
    }
    "0".to_owned()
}

/// The error answering request `id` when it, or its answer, is over a message's size.
fn too_large(id: &str, text: &str) -> String {
    super::requests::error(id, Code::TooLarge, text).to_xml()
}

/// Passes the Node's events on to one program until its outbox is over or the Node ends. A
/// program that fell behind by more than the Node keeps is told everything as it is now
/// ([`NodeCore::told_now`]) in place of what it missed.
async fn forward(
    core: Arc<NodeCore>,
    mut events: tokio::sync::broadcast::Receiver<String>,
    out: super::Outbox,
) {
    use tokio::sync::broadcast::error::RecvError;
    loop {
        match events.recv().await {
            Ok(m) => {
                if !out.send(m) {
                    return;
                }
            }
            Err(RecvError::Lagged(_)) => {
                // (From here on, then what is so now: none of the older ones still kept,
                // which would say what isn't so any more after it.)
                events = events.resubscribe();
                let of = core.clone();
                let Ok(now) = tokio::task::spawn_blocking(move || of.told_now()).await else {
                    return;
                };
                if !now.into_iter().all(|m| out.send(m)) {
                    return;
                }
            }
            Err(RecvError::Closed) => return,
        }
    }
}

impl NodeCore {
    /// Serves one program on `stream` until it disconnects (§N.4).
    pub async fn serve<S: AsyncRead + AsyncWrite + Send + 'static>(
        self: Arc<Self>,
        stream: S,
        peer: Peer,
    ) -> io::Result<()> {
        let (mut rd, mut wr) = tokio::io::split(stream);
        let hello = tokio::time::timeout(Duration::from_secs(5), wire::read(&mut rd))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "no node_hello"))??
            .ok_or_else(|| io::Error::other("closed before node_hello"))?;
        if hello.name != "node_hello" {
            return Err(io::Error::other(format!(
                "expected node_hello, got {}",
                hello.name
            )));
        }
        if hello.attr("v").and_then(|v| v.parse::<u32>().ok()) != Some(MAJOR) {
            let refused = Element::new("node_refused")
                .with_attr("v", &MAJOR.to_string())
                .with_attr(
                    "reason",
                    &format!(
                        "this Node speaks version {MAJOR}, the program {}",
                        hello.attr("v").unwrap_or("?")
                    ),
                );
            wire::write(&mut wr, &refused).await?;
            return Ok(());
        }
        // (No control characters, at most 128: the name goes into the program rules,
        // one a line, and the panel.)
        let app: String = hello
            .attr("app")
            .unwrap_or("unnamed program")
            .chars()
            .take(128)
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect::<String>()
            .trim()
            .to_owned();
        let app = if app.is_empty() {
            "unnamed program".to_owned()
        } else {
            app
        };
        let pid = peer
            .pid
            .or_else(|| hello.attr("pid").and_then(|p| p.parse().ok()))
            .unwrap_or(0);
        let exe = peer.exe.clone().unwrap_or_default();
        // Its account: its uid (Unix), or its SIDs asked of the pipe now that it has
        // written (Windows), and whether it is an administrator's with them (read from its
        // process id, a program that ended and whose id an elevated one got counted as one).
        #[cfg(windows)]
        let (owner, admin) = match peer.pipe.and_then(crate::ipc::pipe_client) {
            Some(c) => (
                Some(idn_open_protocol::diag::Owner::Sids(c.sids)),
                c.elevated,
            ),
            None => (None, peer.admin),
        };
        #[cfg(not(windows))]
        let (owner, admin) = (
            peer.uid.map(idn_open_protocol::diag::Owner::Uid),
            peer.admin,
        );
        let approval = self.approval(&exe);
        if approval == Approval::Blocked {
            self.log(&format!(
                "program refused (blocked in the panel): {app} ({exe})"
            ));
            let refused = Element::new("node_refused")
                .with_attr("v", &MAJOR.to_string())
                .with_attr(
                    "reason",
                    "this program is blocked on the IDN Node (idn-node set program-forget=PATH asks again)",
                );
            wire::write(&mut wr, &refused).await?;
            return Ok(());
        }
        let mut welcome = Element::new("node_welcome")
            .with_attr("v", &MAJOR.to_string())
            .with_attr("node", env!("CARGO_PKG_VERSION"))
            .with_attr("fp", &self.fingerprint())
            .with_attr("name", &self.settings().name);
        if approval == Approval::Pending {
            welcome = welcome.with_attr("approval", "pending");
            self.log(&format!(
                "program waiting for approval in the panel: {app} ({})",
                if exe.is_empty() { "path unknown" } else { &exe }
            ));
        }
        wire::write(&mut wr, &welcome).await?;
        let cid = self.next.fetch_add(1, Ordering::Relaxed);
        // One writer: replies, events and messages for this program alone.
        let (raw_tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let tx = super::Outbox::new(raw_tx);
        self.clients.lock_ok().insert(
            cid,
            Client {
                app: app.clone(),
                pid,
                user: peer.user.clone(),
                admin,
                uid: peer.uid,
                owner,
                exe,
                since: SystemTime::now(),
                regs: BTreeMap::new(),
                out: Some(tx.clone()),
                services: None,
                faults: BTreeMap::new(),
            },
        );
        self.log(&format!(
            "program connected: {app} (pid {pid}, {})",
            peer.user
        ));
        let forward = tokio::spawn(forward(self.clone(), self.events.subscribe(), tx.clone()));
        let wtx = tx.clone();
        let (wcore, wapp) = (self.clone(), app.clone());
        let writer = tokio::spawn(async move {
            while let Some(m) = rx.recv().await {
                let n = m.len();
                // (An event or a message over the limit can't go: left out and said, the
                // connection going on. A reply over it was made an error already.)
                let ok = if n > MAX_MESSAGE {
                    wcore.log(&format!(
                        "program {wapp}: a message of {n} bytes, over 1 MiB, not sent"
                    ));
                    true
                } else {
                    wire::write_str(&mut wr, &m).await.is_ok()
                };
                wtx.sent(n);
                if !ok {
                    break;
                }
            }
        });
        // At most this many of one program's requests at once: one program pipelining
        // thousands filled the blocking pool, and everyone else's waited. Reading waits
        // for a place.
        let in_flight = Arc::new(tokio::sync::Semaphore::new(8));
        let result = loop {
            // (A program whose replies piled up unread, or whose writer failed: ended.)
            if tx.over() || writer.is_finished() {
                break Err(std::io::Error::other(
                    "its messages weren't read: connection ended",
                ));
            }
            let m = match next(&mut rd).await {
                Ok(Some(Got::Message(m))) => m,
                // (Read through: answered with an error, the connection going on.)
                Ok(Some(Got::Over { id, bytes })) => {
                    self.log(&format!(
                        "program {app}: a request of {bytes} bytes, over 1 MiB: answered with an error"
                    ));
                    tx.send(too_large(&id, "request over 1 MiB"));
                    continue;
                }
                Ok(None) => break Ok(()),
                Err(e) => break Err(e),
            };
            let Ok(place) = in_flight.clone().acquire_owned().await else {
                break Ok(());
            };
            let core = self.clone();
            let tx = tx.clone();
            // Requests may wait (an admin request, a passphrase derivation): off the
            // runtime's threads, answered in any order (each reply names its id).
            tokio::task::spawn_blocking(move || {
                let _place = place;
                let mut reply = core.handle(cid, &m).to_xml();
                if reply.len() > MAX_MESSAGE {
                    let id = m.attr("id").unwrap_or("0");
                    core.log(&format!(
                        "program request {} (id {id}): its answer of {} bytes is over 1 MiB: \
                         answered with an error",
                        m.name,
                        reply.len()
                    ));
                    reply = too_large(id, "answer over 1 MiB");
                }
                tx.send(reply);
            });
        };
        forward.abort();
        // The program's entry holds a sender of the writer's queue (`Client::out`): it
        // goes first, or the writer would wait for more forever and the entry stay.
        self.pairs.client_gone(cid);
        if let Some(c) = self.clients.lock_ok().remove(&cid) {
            self.log(&format!(
                "program disconnected: {} ({} registration(s) dropped)",
                c.app,
                c.regs.len()
            ));
        }
        // Its hold on the auto-switch ends with it (§N.43.5): after its entry is gone, so
        // a hold request still running finds no program and sets none.
        self.release_site_hold(cid);
        self.sync_needs_gone(cid);
        self.media.program_gone(cid);
        drop(tx);
        let _ = writer.await;
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn framed(ms: &[&[u8]]) -> Vec<u8> {
        let mut b = Vec::new();
        for m in ms {
            b.extend_from_slice(&(m.len() as u32).to_le_bytes());
            b.extend_from_slice(m);
        }
        b
    }

    /// A request over the limit is read through and let go of, its id taken from its
    /// start; the message after it is read as ever, and the stream ends cleanly.
    #[tokio::test]
    async fn a_request_over_the_limit_is_read_through() {
        let mut big = b"<identify id=\"42\" pad=\"".to_vec();
        big.resize(MAX_MESSAGE + 100, b'x');
        big.extend_from_slice(b"\"/>");
        let b = framed(&[&big[..], &b"<identify id=\"43\"/>"[..]]);
        let mut r = &b[..];
        match next(&mut r).await.unwrap() {
            Some(Got::Over { id, bytes }) => assert_eq!((id.as_str(), bytes), ("42", big.len())),
            _ => panic!("not read as over the limit"),
        }
        match next(&mut r).await.unwrap() {
            Some(Got::Message(m)) => assert_eq!(m.attr("id"), Some("43")),
            _ => panic!("the next message not read"),
        }
        assert!(next(&mut r).await.unwrap().is_none());
        // One cut short: an error, as a stream ending inside a message is.
        let b = framed(&[&big[..]]);
        let mut r = &b[..b.len() - 10];
        assert!(next(&mut r).await.is_err());
    }

    /// A program that fell further behind than the Node keeps is told everything as it is
    /// now, not the old events still kept, and goes on being told.
    #[tokio::test]
    async fn a_program_that_fell_behind_is_told_all_again_and_goes_on() {
        let dir = idn_common::testing::TempDir::new("idn-node-serve-lagged");
        let mut s = Settings::defaults();
        s.auto_site = false;
        s.save(&dir.join(SETTINGS_FILE)).unwrap();
        let core = NodeCore::start(dir.path()).unwrap();
        let events = core.events.subscribe();
        for i in 0..1000 {
            let _ = core.events.send(format!("<old n=\"{i}\"/>"));
        }
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let task = tokio::spawn(forward(core.clone(), events, super::super::Outbox::new(tx)));
        let mut said = Vec::new();
        for _ in 0..3 {
            let m = tokio::time::timeout(Duration::from_secs(20), rx.recv());
            said.push(m.await.expect("told in time").expect("still told"));
        }
        let names: Vec<String> = said
            .iter()
            .map(|m| idn_open_protocol::xml::parse(m).unwrap().name)
            .collect();
        assert_eq!(names[0], core.identity().name);
        assert_eq!(names[1], core.clock_element().name);
        assert_eq!(names[2], "idn_directory_result");
        let _ = core.events.send("<new/>".into());
        loop {
            let m = tokio::time::timeout(Duration::from_secs(20), rx.recv());
            let m = m.await.expect("told in time").expect("still told");
            assert!(!m.starts_with("<old"), "{m}");
            if m == "<new/>" {
                break;
            }
        }
        task.abort();
        core.shutdown();
    }

    /// The request's id from a message's start: either quote, any space before it; none
    /// there (or past the first tag) is "0".
    #[test]
    fn the_id_is_found_in_the_start() {
        assert_eq!(id_in(b"<ping id=\"7\" x=\"1\""), "7");
        assert_eq!(id_in(b"<ping\tid='8'/>"), "8");
        assert_eq!(id_in(b"<ping pid=\"9\"/>"), "0");
        assert_eq!(id_in(b"<ping/><x id=\"1\"/>"), "0");
        assert_eq!(id_in(b"<ping x=\"1\""), "0");
        let e: Element =
            idn_open_protocol::xml::parse(&too_large("7", "request over 1 MiB")).unwrap();
        assert_eq!(
            (
                e.name.as_str(),
                e.attr("id"),
                e.attr("code"),
                e.attr("text")
            ),
            (
                "error",
                Some("7"),
                Some("too_large"),
                Some("request over 1 MiB")
            )
        );
    }
}
