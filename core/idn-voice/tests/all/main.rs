//! The crate's integration tests in one program: each file under
//! `tests/` was its own test program, linked again in full every build; on this shared
//! host the links and their output stalled the disk. Each module is a former file;
//! nextest still runs every test in a process of its own.

mod data;
mod dispatch_line;
mod handsets;
mod link;
mod people;
mod recordings;
mod timeline;
mod transcripts;
mod voice;
