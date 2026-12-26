//! The Node beyond media (spec/extensions/idn-node.md §N.44–§N.48): the link to the Site
//! Manager ([`client`], idn-link.md) on the Node's active remembered site ([`sites`],
//! §N.43), the local HTTP API for the machine's own programs ([`local_api`], §N.46), the
//! modules (§N.47: [`health`], [`modbus`], [`poll`], [`actions`], [`sql`], the local MQTT
//! endpoint [`bridge`]), their settings as files ([`modules`], [`settings`], §N.45),
//! remote support (§N.48: [`remote`], [`screen`], [`worker`], [`chat`],
//! [`notice`], [`session`], [`peer`]) and updates over the link ([`update`]).
//!
//! [`service::start`] runs it inside the Node's service: the modules and the local API on
//! every Node, the link while the active site has link addresses. Its files are in the
//! Node's state folder beside the Node's own (§N.2.1).

pub mod actions;
// The machine side of the link, shared with machines that run no Node (idn-link).
pub use idn_link::machine::{client, files, sites, streams};
// The local API's parts of the files and streams.
pub mod bridge;
pub mod chat;
mod copies;
pub mod direct;
mod endpoint;
pub mod files_api;
pub mod handle;
pub mod health;
pub mod local_api;
pub mod modbus;
pub mod modules;
pub mod node_services;
pub mod notice;
pub mod peer;
pub mod poll;
pub mod remote;
pub mod screen;
pub mod service;
pub mod session;
pub mod settings;
pub mod site_relay;
pub mod sql;
pub mod streams_ws;
pub mod update;
pub mod worker;

/// Injecting keyboard and mouse (shared with IDN remote control, R.25: `idn-input`).
pub use idn_input as input;
/// The machine link's pieces (shared: `idn-link`).
pub use idn_link::{config, punch, store, tls, token, transport, wire};
/// The MQTT 5 broker (shared: `idn-mqtt`).
pub use idn_mqtt as mqtt;
/// The HTTP client, the library's (`web::httpc`).
pub use idn_web::httpc;
