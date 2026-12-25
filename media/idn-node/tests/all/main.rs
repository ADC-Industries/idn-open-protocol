//! The crate's integration tests in one program: each file under
//! `tests/` was its own test program, linked again in full every build; on this shared
//! host the links and their output stalled the disk. Each module is a former file;
//! nextest still runs every test in a process of its own.

#[path = "../common/mod.rs"]
mod common;

mod approval;
mod clock;
mod crash;
mod host;
mod hosted_site;
mod media;
mod node;
mod routing;
mod services;
mod simple_pin;
mod site;
mod video;
