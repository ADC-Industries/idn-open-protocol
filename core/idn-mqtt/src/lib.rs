//! IDN's MQTT crate: how a name is written as one topic level ([`topic`], always built,
//! std alone) and the MQTT 5 broker IDN's Site Managers run (the `broker` feature, on by
//! default). A crate that only publishes into a broker takes the first without the
//! second's network dependencies.
//!
//! The broker is the site's one (idn-site-manager.md §SM.6: where the site's programs,
//! outside systems and an application server meet) or a Node's local endpoint — the
//! broker's `Role` says which. It does QoS 0 and 1 (2 is answered as 1), retained
//! messages, persistent sessions kept in its store (an application server that is down
//! finds its messages waiting), wills, and logins per application. Topics under `idn/`
//! that only the Site Manager writes (its own, what machines send, their status and
//! reports) are closed to clients; commands to machines and answers to their requests are
//! handed to the Site Manager only when it turns MQTT commands on.

#[cfg(feature = "broker")]
mod broker;
#[cfg(feature = "broker")]
pub use broker::*;

pub mod topic;
