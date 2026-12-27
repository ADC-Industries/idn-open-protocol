//! IDN as an ASIO driver (spec/extensions/idn-node.md §N.14): an ASIO program (a DAW,
//! vMix, Reaper, …) gets IDN channels both ways, with no sound card and no kernel driver.
//!
//! - Its **outputs** are an IDN source named after the program (`HOST (Reaper)`), which
//!   the routing matrix routes anywhere.
//! - Its **inputs** are a routable receiver of the same name on this machine's IDN Node:
//!   whatever the matrix routes to it plays there, each transmitter through its own lane
//!   (buffer and drift correction), by site time where the site clock runs.
//! - Both wait for the **Node**: while it doesn't answer the program runs, its inputs silent
//!   and its outputs not on the network, never unencrypted. With `IDN_NODE=off` there is
//!   none to wait for: outputs only, unencrypted.
//! - Its **clock** is this machine's: a thread of its own calls the program's
//!   `bufferSwitch` every buffer and sends the outputs the moment the program has written
//!   them.
//!
//! The ASIO interface itself (the COM object hosts load, and its factory) is `object.rs`,
//! on IDN's own interface definitions (idn-asio-abi, from cwASIO's MIT headers; no
//! Steinberg SDK); it hands this crate plain values only (the `idn_asio_*` functions
//! in `c_functions.rs`). Everything here also runs, and is tested, without it.
//!
//! # Safety
//!
//! Every `idn_asio_*` entry point has one contract: `p` is a driver from
//! [`idn_asio_new`] not yet freed, and each pointer argument is valid for the call (the
//! shim's own variables and buffers).
#![allow(clippy::missing_safety_doc)] // the contract is stated once, above

mod c_functions;
#[cfg(windows)]
mod com;
mod config;
mod driver;
/// The library's entry points on Linux (cwASIO's): `instantiateDriver`, `registerDriver`, …
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(any(windows, target_os = "linux"))]
mod object;

pub use c_functions::{
    idn_asio_buffer, idn_asio_buffer_sizes, idn_asio_can_rate, idn_asio_channel_name,
    idn_asio_channels, idn_asio_create_buffers, idn_asio_dispose_buffers, idn_asio_error,
    idn_asio_free, idn_asio_init, idn_asio_latencies, idn_asio_new, idn_asio_new_instance,
    idn_asio_position, idn_asio_rate, idn_asio_set_rate, idn_asio_start, idn_asio_stop,
};
pub use config::{Config, DEFAULT_INSTANCE};
pub use driver::Driver;
pub(crate) use driver::{idle, on_a_clock, on_another_clock};
use std::ffi::c_void;

/// The rates offered: IDN's own (88.2 kHz, which nothing else in IDN runs at, is not:
/// a program that chose it got a rate the desk can't give).
pub const RATES: [u32; 3] = idn_open_protocol::node::rate::RATES;
/// Buffer sizes: smallest, largest, preferred (frames; powers of two between).
pub const BUFFER: (u32, u32, u32) = (32, 2048, 256);

/// The program's buffer switch, called by the clock: (its context, the half to process,
/// samples since start, nanoseconds of this machine's clock).
pub type Switch = unsafe extern "C" fn(*mut c_void, i32, u64, u64);
