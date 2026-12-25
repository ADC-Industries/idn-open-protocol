//! A Voice program's connection to the server (idn-voice.md §V.9, §V.10): the WebSocket a
//! feed token opens, its messages read as [`ServerMessage`], its commands and sound written.
//! One copy for `voice-feed` and `voice-out` (idn-ffmpeg). Blocking, on the caller's thread;
//! no reconnecting: such a program ends and is run again.

use crate::frame::uplink;
use crate::message::{ClientMessage, ServerMessage};
use std::io;
use std::net::TcpStream;
use std::time::{Duration, Instant};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

/// How long the server's `hello` is waited for.
const HELLO_WITHIN: Duration = Duration::from_secs(3);

/// What a read gave.
#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    /// A message, and its text.
    Message {
        message: ServerMessage,
        text: String,
    },
    /// A sound frame's bytes ([`crate::AudioFrame::parse`]).
    Sound(Vec<u8>),
    /// The server closed the connection.
    Closed,
    /// Nothing within the wait, or nothing for the program.
    Nothing,
}

/// The connection.
pub struct Feed {
    ws: WebSocket<MaybeTlsStream<TcpStream>>,
}

fn err(e: tungstenite::Error) -> io::Error {
    io::Error::other(e.to_string())
}

/// The address with the program's token.
fn address(url: &str, token: &str) -> String {
    format!("{url}?feed={token}")
}

impl Feed {
    /// Connects to the Voice WebSocket at `url` with the program's `token`.
    pub fn connect(url: &str, token: &str) -> io::Result<Feed> {
        let (ws, _) = tungstenite::connect(address(url, token)).map_err(err)?;
        Ok(Feed { ws })
    }

    /// How long a [`Feed::recv`] waits at most (more than zero), on a plain WebSocket.
    pub fn set_wait(&self, wait: Duration) -> io::Result<()> {
        match self.ws.get_ref() {
            MaybeTlsStream::Plain(s) => s.set_read_timeout(Some(wait)),
            _ => Ok(()),
        }
    }

    /// The next thing from the server.
    pub fn recv(&mut self) -> io::Result<Event> {
        match self.ws.read() {
            Ok(Message::Text(t)) => {
                let text = t.to_string();
                Ok(Event::Message {
                    message: ServerMessage::parse(&text),
                    text,
                })
            }
            Ok(Message::Binary(b)) => Ok(Event::Sound(b.into())),
            Ok(Message::Close(_)) => Ok(Event::Closed),
            Ok(_) => Ok(Event::Nothing),
            Err(tungstenite::Error::Io(e))
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                Ok(Event::Nothing)
            }
            Err(e) => Err(err(e)),
        }
    }

    /// Waits up to 3 s for the server's `hello` (what comes before it is let go) and
    /// returns it; `None` if it didn't come in time. The wait of a read is then 100 ms.
    pub fn wait_hello(&mut self) -> io::Result<Option<ServerMessage>> {
        let until = Instant::now() + HELLO_WITHIN;
        self.set_wait(Duration::from_millis(100))?;
        while Instant::now() < until {
            match self.recv()? {
                Event::Message { message, .. }
                    if matches!(message, ServerMessage::Hello { .. }) =>
                {
                    return Ok(Some(message));
                }
                Event::Closed => {
                    return Err(io::Error::other("the server closed the connection"));
                }
                _ => {}
            }
        }
        Ok(None)
    }

    /// Sends a command.
    pub fn send(&mut self, m: ClientMessage) -> io::Result<()> {
        self.ws.send(Message::Text(m.to_json().into())).map_err(err)
    }

    /// Sends an Opus packet of the program's talk.
    pub fn send_sound(&mut self, packet: &[u8]) -> io::Result<()> {
        self.ws
            .send(Message::Binary(uplink(packet).into()))
            .map_err(err)
    }

    /// Says goodbye (a connection already gone is no matter).
    pub fn close(&mut self) {
        let _ = self.ws.close(None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn the_token_goes_in_the_address() {
        assert_eq!(
            address("ws://127.0.0.1:29203/voice/ws", "abc"),
            "ws://127.0.0.1:29203/voice/ws?feed=abc"
        );
    }

    /// Against a real WebSocket: the `hello` found behind another message, sound and a
    /// close told apart, and the commands and sound on the wire byte for byte.
    #[test]
    fn what_goes_over_the_wire() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("ws://{}/voice/ws", l.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            let mut ws = tungstenite::accept(s).unwrap();
            for t in [r#"{"t":"presence"}"#, r#"{"t":"hello","frame_ms":10}"#] {
                ws.send(Message::Text(t.into())).unwrap();
            }
            ws.send(Message::Binary(vec![1u8, 2, 3].into())).unwrap();
            let got: Vec<Message> = (0..4).map(|_| ws.read().unwrap()).collect();
            ws.close(None).unwrap();
            // (Until the client is gone, so what it hasn't read yet isn't lost.)
            while ws.read().is_ok() {}
            got
        });
        let mut feed = Feed::connect(&url, "abc").unwrap();
        assert_eq!(
            feed.wait_hello().unwrap(),
            Some(ServerMessage::Hello {
                frame_ms: Some(10),
                jitter: None,
                channels: None,
                joined: None,
            })
        );
        feed.set_wait(Duration::from_secs(10)).unwrap();
        assert_eq!(feed.recv().unwrap(), Event::Sound(vec![1, 2, 3]));
        feed.set_wait(Duration::from_millis(1)).unwrap();
        assert_eq!(feed.recv().unwrap(), Event::Nothing);
        feed.send(ClientMessage::TalkOn { channel: 7 }).unwrap();
        feed.send_sound(&[0xf8, 5, 6]).unwrap();
        feed.send(ClientMessage::TalkOff).unwrap();
        feed.send(ClientMessage::Ping).unwrap();
        feed.set_wait(Duration::from_secs(10)).unwrap();
        assert_eq!(feed.recv().unwrap(), Event::Closed);
        drop(feed);
        assert_eq!(
            server.join().unwrap(),
            [
                Message::Text(r#"{"t":"talk","on":true,"channel":7}"#.into()),
                Message::Binary(vec![1u8, 0xf8, 5, 6].into()),
                Message::Text(r#"{"t":"talk","on":false}"#.into()),
                Message::Text(r#"{"t":"ping"}"#.into()),
            ]
        );
    }
}
