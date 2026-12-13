//! What the IDN Node service and its session agent run on a machine
//! (spec/extensions/idn-node.md): the settings of its bridges and services
//! ([`bridges`]) and the session agent that runs the desktop's share of them
//! ([`session`]).
//!
//! Until 2026-12-09 these were `idn_node_support::bridges` and
//! `idn_node_support::session`. A program that sends or receives media, or asks
//! the Node for its settings ([`idn_open_protocol::node::Node`]), doesn't need them.

pub mod bridges;
pub mod session;
