//! The link's integration tests (src/link, idn-node.md §N.44–§N.48), with the Site
//! Manager's link side (`idn_site_manager::link`), in one program: nextest still runs
//! every test in a process of its own.

mod common;

mod bandwidth;
mod files;
mod link;
mod mqtt;
#[cfg(feature = "postgres")]
mod postgres;
mod shared_door;
mod sidecar;
mod sql;
mod stage2;
mod stage3;
mod streams;
mod tenants;
