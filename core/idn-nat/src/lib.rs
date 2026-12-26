//! Getting UDP through NATs (spec/extensions/idn-nat.md), for any IDN program that wants a
//! peer behind a router to reach it, or to reach a peer behind one:
//!
//! - [`stun`]: a minimal STUN client, what a UDP socket's address looks like from outside.
//! - [`punch`]: hole punching, and [`punch::SharedUdp`], a socket quinn runs QUIC on that
//!   STUN and punching share, so the address STUN reports is the one QUIC is reached at.
//! - [`portmap`]: asking the router to forward a UDP port (PCP, NAT-PMP, UPnP IGD).
//! - [`upgrade`]: when a link that fell back to another transport (a WebSocket) tries
//!   QUIC again (NAT.4). Shared by the Site Manager's machine link and the Voice client.
//!
//! The first three read nothing from the environment and decide nothing on their own: the
//! caller passes its choices in `StunOptions`, `PunchOptions` and `portmap::Want`. They
//! need the `net` feature (on by default); without it only [`upgrade`] is built, with
//! nothing but std and idn-common, for a phone library. The Site Manager's link (idn-link.md §L.4.4) is
//! the first user.

#[cfg(feature = "net")]
mod ask;
#[cfg(feature = "door")]
pub mod door;
#[cfg(feature = "net")]
pub mod portmap;
#[cfg(feature = "net")]
pub mod punch;
#[cfg(feature = "net")]
pub mod stun;
pub mod upgrade;

#[cfg(feature = "net")]
pub use punch::PunchOptions;
#[cfg(feature = "net")]
pub use stun::StunOptions;
