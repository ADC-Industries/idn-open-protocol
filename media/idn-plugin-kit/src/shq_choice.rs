//! Which SpeedHQ decode a source uses: the GPU first, in f64 and, if that doesn't keep
//! up, f32, then the CPU's own decoder, each on the source's own pictures for a moment;
//! the one that keeps up at the least CPU is kept (the library's measured choice,
//! `idn_open_protocol::choose`). The GPU only when it saves a tenth of the CPU or more:
//! its pictures wait for the upload and the read-back (on a Radeon 680M: 11–14 ms more
//! hold-back, and no saving on a test card, where the CPU's inverse DCT is cheap). A
//! source's setting can fix it instead ([`Prefer`]).

pub use idn_shq_gpu::{Mode, Prefer, candidates};

/// The share of the CPU decoder's CPU the GPU must save to be kept (grainy camera
/// pictures are the usual case; 15% was measured there on a 680M).
const SAVING: f64 = 0.10;

/// A source's measured choice.
pub type Choice = idn_open_protocol::choose::Choice<Mode>;

/// The choice among `candidates` (in the order to try them).
pub fn choice(candidates: Vec<Mode>) -> Choice {
    Choice::new(candidates, SAVING, "SpeedHQ decoded by")
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_shq_gpu::idct::Precision;
    const F64: Mode = Mode::Gpu(Precision::F64);
    const F32: Mode = Mode::Gpu(Precision::F32);

    /// The SpeedHQ ways in the library's measured choice: the CPU decoder is the CPU's.
    #[test]
    fn the_cpu_decoder_is_the_fallback() {
        use idn_open_protocol::choose::Candidate as _;
        assert!(F64.on_gpu() && F32.on_gpu() && !Mode::Cpu.on_gpu());
        let mut c = choice(vec![F64, Mode::Cpu]);
        c.gpu_failed();
        assert_eq!(c.mode, Mode::Cpu);
    }
}
