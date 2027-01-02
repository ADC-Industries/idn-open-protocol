//! The control WebSocket (§V.8): JSON both ways, and on the WebSocket path (the fallback,
//! and handsets' reliable path, §V.13) the sound too (binary messages). A client's binary
//! message is one Opus frame: a kind byte (1) then the packet; what it is sent comes from
//! its `hub::FrameQueue` (and replays as `hub::Out::Frame`). The session itself is
//! `session.rs`'s, shared with IDN's link (§V.14).

use crate::Voice;
use crate::hub::Who;
use crate::pushes::DataAcks;
use crate::session::{Reader, Writer};
use axum::extract::ws::WebSocket;
use futures_util::StreamExt;
use std::net::IpAddr;

/// A connection's life: hello, commands and sound until it closes or is silent for the
/// site's `idle_timeout_s` (30 s). A handset's (§V.13) may come back to its session with
/// `resume`, a token from a `hello`, and `have`, its last `seq` from each talker; its
/// session waits for that when the link goes. `acks`: what its client said of app data.
pub(crate) async fn session(
    voice: Voice,
    socket: WebSocket,
    who: Who,
    peer: IpAddr,
    resume: Option<String>,
    have: Option<String>,
    acks: DataAcks,
) {
    let (tx, rx) = socket.split();
    crate::session::run(
        voice,
        (Reader::Ws(rx), Writer::Ws(tx)),
        who,
        peer,
        resume,
        have,
        acks,
    )
    .await
}

/// A connection that signs in by its first message (`GET /ws?auth=first`: a browser can't
/// set a header on a WebSocket, and a credential never goes in a URL): `{"t": "auth",
/// "credential", "resume", "have", "data_ack", "data_from"}` within the link's deadline, taken as the link's `auth`
/// frame is. Anything else first, or nothing in time: `{"t": "error", "what": "auth"}`,
/// then the socket closed. `https`: whether a credential that crosses HTTPS only may be
/// taken on it. `waiting` (its place among the connections not yet signed in) is let go
/// once it has signed in.
pub async fn signing_in(
    voice: Voice,
    mut socket: WebSocket,
    peer: IpAddr,
    client: IpAddr,
    https: bool,
    waiting: idn_web::limits::ConnSlot,
) {
    use axum::extract::ws::Message;
    let first = tokio::time::timeout(crate::link::AUTH_WITHIN, async {
        loop {
            match socket.recv().await {
                Some(Ok(Message::Text(t))) => {
                    return serde_json::from_str::<serde_json::Value>(t.as_str()).ok();
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                _ => return None,
            }
        }
    })
    .await
    .ok()
    .flatten();
    let signed = match crate::http::people::auth_message(first) {
        Ok(auth) => crate::http::people::sign_in(&voice, &auth, https).await,
        Err(why) => Err(why),
    };
    match signed {
        Ok(s) => {
            drop(waiting);
            let mut who: Who = s.who;
            who.client = Some(client);
            session(voice, socket, who, peer, s.resume, s.have, s.acks).await
        }
        Err(why) => {
            // Told, then closed; the client closes once it has read it (a while at most).
            let e = crate::session::err("auth", &why);
            let linger = std::time::Duration::from_secs(2);
            let _ = tokio::time::timeout(linger, async {
                socket.send(Message::Text(e.to_string().into())).await?;
                socket.send(Message::Close(None)).await?;
                while let Some(Ok(_)) = socket.recv().await {}
                Ok::<(), axum::Error>(())
            })
            .await;
        }
    }
}
