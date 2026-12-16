//! The plugin's one GPU device, opened at first use and shared in the host's process: a
//! host's GPU views (pictures drawn from GPU textures, §E.27) and SpeedHQ's
//! reconstruction ([`shq_gpu`]). Vulkan on Linux, Direct3D 12 on Windows (where a host on
//! Direct3D 11 opens textures shared from it), the high-performance GPU.

use std::sync::{Arc, OnceLock};

/// The device and what it is.
pub struct Device {
    pub hand: idn_open_protocol::gpu::GpuHandIn,
    /// For the log: `Radeon 680M (Vulkan)`.
    pub name: String,
    /// A real GPU (not a software one).
    pub real: bool,
}

/// The device, opened at the first call; the same error after a failure.
pub fn device() -> Result<&'static Device, String> {
    static DEVICE: OnceLock<Result<Device, String>> = OnceLock::new();
    DEVICE
        .get_or_init(open_device)
        .as_ref()
        .map_err(Clone::clone)
}

fn open_device() -> Result<Device, String> {
    use idn_open_protocol::gpu::{AdapterOpts, Software};
    let adapter = idn_open_protocol::gpu::adapter(&AdapterOpts {
        backends: Some(if cfg!(windows) {
            wgpu::Backends::DX12
        } else {
            wgpu::Backends::VULKAN
        }),
        software: Software::Allowed,
        ..Default::default()
    })?;
    let real = adapter.get_info().device_type != wgpu::DeviceType::Cpu;
    // NV12 textures where offered: H.264/HEVC pictures decoded with Direct3D 12 on this
    // device stay on it (§E.27). f64 shaders where there are, and the adapter's own limits:
    // SpeedHQ reconstructed as the CPU would, up to 8K.
    let hand = idn_open_protocol::gpu::open_on(
        &adapter,
        &wgpu::DeviceDescriptor {
            label: Some("IDN Source (GPU)"),
            required_features: adapter.features()
                & (wgpu::Features::TEXTURE_FORMAT_NV12 | wgpu::Features::SHADER_F64),
            required_limits: adapter.limits(),
            ..Default::default()
        },
    )?;
    // (A wgpu error kept rather than the host stopped by wgpu's default handler's panic.)
    let _ = idn_open_protocol::gpu::catch_errors(&hand.device);
    Ok(Device {
        name: idn_open_protocol::gpu::adapter_name(&adapter),
        hand,
        real,
    })
}

/// SpeedHQ's reconstruction on the plugin's device ([`device`]): one device in the host's
/// process, not one more. `None` without a real GPU.
pub fn shq_gpu() -> Option<Arc<idn_shq_gpu::Gpu>> {
    static GPU: OnceLock<Option<Arc<idn_shq_gpu::Gpu>>> = OnceLock::new();
    GPU.get_or_init(|| {
        let d = device().ok().filter(|d| d.real)?;
        let mut g = idn_shq_gpu::Gpu::adopt(d.hand.device.clone(), d.hand.queue.clone());
        g.name = d.name.clone();
        Some(Arc::new(g))
    })
    .clone()
}
