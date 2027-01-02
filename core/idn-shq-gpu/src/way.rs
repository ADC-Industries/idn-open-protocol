//! The ways to make a SpeedHQ picture, and which may be tried: the GPU's inverse DCT, in
//! f64 or f32, or the CPU's own decoder.

use crate::idct::Precision;

/// A way to make a SpeedHQ picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// The bitstream read on the CPU, the inverse DCT on the GPU in this arithmetic.
    Gpu(Precision),
    /// The CPU's own decoder, on every core.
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

/// A setting: measured, or fixed. The GPU is "hybrid" in fact (the bitstream read on the
/// CPU, the inverse DCT on the GPU): no SpeedHQ decoder runs wholly on a GPU.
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
}
