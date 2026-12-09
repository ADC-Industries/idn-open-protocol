//! A machine's side of the link (idn-link.md §L.4–§L.9): the link client that joins a
//! site by token and keeps the machine link up (QUIC on the site's door, else the
//! WebSocket), its site slots, the files sent both ways, and the live streams. The IDN
//! Node runs it with its own site store; a machine with no Node around it (the Android
//! display, `idn-fake-machine`) runs it standalone.

pub mod client;
pub mod files;
pub mod sites;
pub mod streams;
