//! IDN Node's service (spec/extensions/idn-node.md): the Node itself ([`server`]), the
//! processes its settings start ([`supervisor`]), updates from the Site Manager
//! ([`update`]), and the link to the Site Manager with the modules and the local API for
//! the machine's programs ([`link`]). What every program uses to talk to its Node, and
//! the Node's settings, are in the library (`idn_open_protocol::node`).
// The Node's status is one `json!` of every setting: past the default 128 levels.
#![recursion_limit = "256"]

#[doc(hidden)]
pub mod asker;
pub mod awake;
pub mod cloud;
#[doc(hidden)]
pub mod drivers;
/// `idn-node group-setup` / `group-remove`: the idn group on Windows.
mod group_setup;
pub mod host;
#[doc(hidden)]
pub mod ipc;
pub mod link;
pub mod media;
pub mod pairs;
#[doc(hidden)]
pub mod panel;
pub mod panel_state;
/// The `idn-node` program as a call ([`program::main_at`]).
pub mod program;
/// How the doors say no: a refusal with its code.
mod refused;
/// The machine's routers, run in the Node's process (§N.29).
mod routers;
#[doc(hidden)]
pub mod server;
#[doc(hidden)]
pub mod service;
/// The `idn-session` program as a call ([`session_program::main_with`]).
pub mod session_program;
/// The setup commands (§N.2.1) and the link's own (`join --token`, `secret`, `module`,
/// `token --new`, `polkit-check`).
mod setup;
/// This machine's named storage locations.
pub mod storage;
#[doc(hidden)]
pub mod virtual_screen;
/// Why a call of [`host::Handle`] was refused: its `code` ([`idn_common::code::Code`]) for
/// a program to act on, and the text a person reads.
pub use idn_common::code::Refusal as NodeError;
/// The services' supervisor, shared with `idn session` ([`idn_common::supervisor`]).
pub use idn_common::supervisor;
pub mod update;
