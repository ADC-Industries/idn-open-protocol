//! What sound needs beside the sound engine (`idn-sound`, which plays a source by its
//! samples' numbers): when a program's blocks are due ([`pace`]), a rate converter and the
//! servo that steers it (a capture's).

pub mod pace;
#[doc(hidden)]
pub mod resample;
#[doc(hidden)]
pub mod servo;

// (It lives with the site clock; here for whoever plays by it.)
pub use crate::node::clock::site_time;
