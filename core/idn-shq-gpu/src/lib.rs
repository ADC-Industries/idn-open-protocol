//! SpeedHQ pictures reconstructed on the GPU from their coefficients (perf queue 2b): the
//! CPU reads the bitstream (`InputConfig::coefficients`), the GPU does the inverse DCT
//! and writes the samples. [`idct`] is the reconstruction itself (the switcher keeps the
//! pictures on the GPU for its compositor); [`Reconstructor`] reads them back, for a
//! receiver that hands samples on (the OBS plugin). [`OrCpu`] is every receiver's rule for
//! falling back to the CPU (a too-large picture alone; a failing GPU until it is tried
//! again), and [`Decode`] the measured choice between the two on top of it, for receivers
//! that leave the pictures on the GPU (the switcher, the display).

/// The inverse DCT itself, now in the library (`idn_open_protocol::shq::gpu_idct`).
pub use idn_open_protocol::shq::gpu_idct as idct;
mod decode;
mod fallback;
mod readback;
mod way;

pub use decode::{Came, Decode, Told};
pub use fallback::{Note, OrCpu, Rebuilt};
pub use readback::{Gpu, Reconstructor};
pub use way::{Mode, Prefer, candidates};
