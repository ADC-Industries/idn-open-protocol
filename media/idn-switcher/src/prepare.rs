//! The GPU made ready before any switcher starts ([`prepare_gpu`]): every shader the
//! switcher uses compiled once by the driver, so that they are in the driver's own cache
//! on disk when a switcher starts. (With that cache empty, the first start took seconds
//! and several hundred MB more for a moment, in the process that then runs for weeks.)

use crate::gpu::{Gpu, Mixing};
use crate::idct::{Precision, Recon};
use idn_open_protocol::color::Transfer;
use idn_open_protocol::gpu::{PlaneNarrow, PlaneShrink};
use idn_open_protocol::shq::gpu_encode::GpuShqEncoder;
use std::time::{Duration, Instant};

/// The picture composed to try the pipelines. They don't depend on the program's size.
const SIZE: (usize, usize) = (320, 180);

/// What [`prepare_gpu`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PrepareReport {
    /// The GPU, as the switcher's state names it: `AMD Radeon 680M (Vulkan)`
    /// (`host-provided device` for one given to [`prepare_gpu_on`]).
    pub adapter: String,
    /// How long it all took. (Whether the driver compiled or found its cache filled, it
    /// doesn't say.)
    pub took: Duration,
    /// What this GPU can't run, each with why: a switcher here does without it too.
    pub left_out: Vec<String>,
}

impl std::fmt::Display for PrepareReport {
    /// One line: the GPU and the time.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "GPU {} prepared in {:.1} s",
            self.adapter,
            self.took.as_secs_f64()
        )
    }
}

/// Compiles the switcher's shaders on the GPU a switcher would composite on, then lets
/// everything go: the driver keeps them in its cache on disk, and the next start of a
/// switcher is as quick and as small as any later one. `Err` says why there is no GPU to
/// composite on (a switcher then composites on the CPU, with nothing to prepare).
///
/// Call it once after an install, and after an update of IDN or of the GPU's driver, before
/// a switcher starts: as the account the switcher runs as, with the same environment (the
/// driver's cache belongs to the account, the GPU and the driver's version). When the
/// driver has to compile it takes seconds and several hundred MB for a moment, so rather in
/// a short-lived process (`idn-switcher prepare` is this call). It blocks until done.
///
/// It takes no program size: the shaders are the same for every size. Those of SDR and of HDR
/// programs are both prepared.
pub fn prepare_gpu() -> Result<PrepareReport, String> {
    prepare(None)
}

/// [`prepare_gpu`] on the host's own device, for a host that gives its switcher one
/// ([`SwitcherConfig::gpu_device`](crate::SwitcherConfig::gpu_device)): made with the same
/// adapter, features and limits as the one the switcher will get. `Err` when the device
/// doesn't suit the compositor ([`Gpu::with_device`]). The device stays the host's, and an
/// error of the GPU's goes to the host's own handler.
pub fn prepare_gpu_on(device: wgpu::Device, queue: wgpu::Queue) -> Result<PrepareReport, String> {
    prepare(Some((device, queue)))
}

fn prepare(device: Option<(wgpu::Device, wgpu::Queue)>) -> Result<PrepareReport, String> {
    let began = Instant::now();
    // As a switcher's start makes it. (All let go on return: the driver finishes writing
    // its cache as the device goes.)
    let gpu = crate::engine::gpu_from(None, device, SIZE.0, SIZE.1)?;
    let adapter = gpu.name.clone();
    let made = make_all(gpu);
    // What compiling took is given back, as at a switcher's start.
    idn_common::memory::trim();
    Ok(PrepareReport {
        adapter,
        took: began.elapsed(),
        left_out: made?,
    })
}

/// Every pipeline the switcher makes on its GPU, at its start or when first needed, by the
/// constructors it uses itself; then pictures composed. What this GPU can't run comes back
/// with why.
fn make_all(mut gpu: Gpu) -> Result<Vec<String>, String> {
    let (w, h) = SIZE;
    let hand = gpu.hand_in();
    let mut left_out = Vec::new();
    // At the start: the scenes, the inputs' filters.
    let mut scenes = gpu.scene_drawer();
    let _filters = gpu.filter_gpu();
    // SpeedHQ pictures' reconstruction is made with the compositor, in f64 where the GPU
    // has it; a machine set to `fast` uses f32, and says so only through its Node.
    if gpu.precision() == Precision::F64 {
        drop(Recon::new(&hand.device, Precision::F32));
    }
    // When first needed: tiles and proxies shrunk, the outputs' SpeedHQ, decoded pictures
    // and the encoders' input.
    drop(PlaneShrink::new(&hand.device));
    drop(PlaneNarrow::new(&hand.device));
    if let Err(e) = GpuShqEncoder::new(&hand) {
        left_out.push(format!("SpeedHQ encoded on the GPU: {e}"));
    }
    #[cfg(feature = "ffmpeg")]
    left_out.extend(idn_ffmpeg::prepare_gpu(&hand));
    // Used once (an empty scene, an SDR program mixed both ways and an HDR one), and the GPU's
    // errors since the beginning looked at.
    scenes.render(w, h, &[], &|_| None, false, false)?;
    gpu.warm_up(w, h)?;
    // (The linear mix's are the same for SDR and HDR programs.)
    gpu.mixing = Mixing::Linear;
    gpu.warm_up(w, h)?;
    gpu.mixing = Mixing::Coded;
    // (PQ and HLG are the same shaders.)
    gpu.set_hdr(Transfer::Pq);
    gpu.warm_up(w, h)?;
    Ok(left_out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_common::sync::LockOk as _;

    #[test]
    fn the_report_is_one_line_with_the_gpu_and_the_time() {
        let r = PrepareReport {
            adapter: "Some GPU (Vulkan)".into(),
            took: Duration::from_millis(2_710),
            left_out: vec!["something: why".into()],
        };
        assert_eq!(r.to_string(), "GPU Some GPU (Vulkan) prepared in 2.7 s");
    }

    /// The GPU prepared, a compositor made after it as a switcher's start makes it, and the
    /// same on a host's device, which goes on working.
    #[test]
    fn a_compositor_starts_after_the_gpu_was_prepared() {
        let _one = crate::GPU_TESTS.lock_ok();
        let (w, h) = SIZE;
        if let Err(e) = Gpu::new(w, h) {
            idn_common::testing::skip("gpu", e);
            return;
        }
        let r = prepare_gpu().unwrap();
        eprintln!("{r}; left out: {:?}", r.left_out);
        let mut gpu = crate::engine::gpu_from(None, None, w, h).unwrap();
        assert_eq!(gpu.name, r.adapter, "the GPU a switcher takes");
        gpu.warm_up(w, h).unwrap();
        let hand = gpu.hand_in();
        let r = prepare_gpu_on(hand.device, hand.queue).unwrap();
        assert_eq!(r.adapter, "host-provided device");
        gpu.warm_up(w, h).unwrap();
    }
}
