//! The library's integration tests in one program (as idn-voice's): against the real
//! Voice server in-process over the WebSocket, against a QUIC server of the tests' own
//! for the link's framing, and against the real server's QUIC, on a door of its own and on
//! one two sites share.

mod common;
mod door;
mod quic;
mod quic_server;
mod websocket;
