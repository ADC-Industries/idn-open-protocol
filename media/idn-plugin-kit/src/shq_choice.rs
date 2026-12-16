//! Which SpeedHQ decode a source uses: the GPU first, in f64 and, if that doesn't keep
//! up, f32, then the CPU's own decoder, each on the source's own pictures for a moment;
//! the one that keeps up at the least CPU is kept (the library's measured choice,
//! `idn_open_protocol::choose`). The GPU only when it saves a tenth of the CPU or more:
//! its pictures wait for the upload and the read-back (on a Radeon 680M: 11–14 ms more
//! hold-back, and no saving on a test card, where the CPU's inverse DCT is cheap). A
//! source's setting can fix it instead ([`Prefer`]).

use idn_shq_gpu::idct::Precision;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Gpu(Precision),
    Cpu,
}

impl std::fmt::Display for Mode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Mode::Gpu(Precision::F64) => write!(f, "the GPU (f64)"),
            Mode::Gpu(Precision::F32) => write!(f, "the GPU (f32)"),
            Mode::Cpu => write!(f, "the CPU decoder"),
        }
    }
}

impl idn_open_protocol::choose::Candidate for Mode {
    const CPU: Self = Mode::Cpu;
}

/// The share of the CPU decoder's CPU the GPU must save to be kept (grainy camera
/// pictures are the usual case; 15% was measured there on a 680M).
const SAVING: f64 = 0.10;

/// A source's measured choice.
pub type Choice = idn_open_protocol::choose::Choice<Mode>;

/// The choice among `candidates` (in the order to try them).
pub fn choice(candidates: Vec<Mode>) -> Choice {
    Choice::new(candidates, SAVING, "SpeedHQ decoded by")
}

/// A source's setting: measured, or fixed. The GPU is "hybrid" in
/// fact (the bitstream read on the CPU, the inverse DCT on the GPU): no SpeedHQ decoder
/// runs wholly on a GPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Prefer {
    #[default]
    Auto,
    Gpu,
    Cpu,
}

impl Prefer {
    /// From the saved setting.
    pub fn from_setting(v: Option<&str>) -> Prefer {
        match v {
            Some("gpu") => Prefer::Gpu,
            Some("cpu") => Prefer::Cpu,
            _ => Prefer::Auto,
        }
    }
}

/// What to try, in order, for `prefer`: `gpu` says whether there is a usable GPU and
/// whether it has f64; `idct` is what `IDN_GPU_IDCT` fixes the arithmetic at, if set.
pub fn candidates(prefer: Prefer, gpu: Option<bool>, idct: Option<Precision>) -> Vec<Mode> {
    let Some(has_f64) = gpu.filter(|_| prefer != Prefer::Cpu) else {
        return vec![Mode::Cpu];
    };
    let mut v = Vec::new();
    if has_f64 && idct != Some(Precision::F32) {
        v.push(Mode::Gpu(Precision::F64));
    }
    if idct != Some(Precision::F64) || !has_f64 {
        v.push(Mode::Gpu(Precision::F32));
    }
    if prefer == Prefer::Auto {
        v.push(Mode::Cpu);
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    const F64: Mode = Mode::Gpu(Precision::F64);
    const F32: Mode = Mode::Gpu(Precision::F32);

    #[test]
    fn the_setting_decides_what_is_tried() {
        use Prefer::*;
        assert_eq!(candidates(Auto, Some(true), None), [F64, F32, Mode::Cpu]);
        assert_eq!(candidates(Auto, Some(false), None), [F32, Mode::Cpu]);
        assert_eq!(candidates(Auto, None, None), [Mode::Cpu]);
        assert_eq!(candidates(Gpu, Some(true), None), [F64, F32]);
        assert_eq!(candidates(Gpu, Some(true), Some(Precision::F32)), [F32]);
        assert_eq!(candidates(Gpu, Some(false), Some(Precision::F64)), [F32]);
        assert_eq!(candidates(Gpu, None, None), [Mode::Cpu]);
        assert_eq!(candidates(Cpu, Some(true), None), [Mode::Cpu]);
        assert_eq!(Prefer::from_setting(Some("gpu")), Gpu);
        assert_eq!(Prefer::from_setting(Some("hybrid")), Auto);
        assert_eq!(Prefer::from_setting(None), Auto);
    }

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
