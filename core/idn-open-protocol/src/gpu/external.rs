//! Vulkan's external memory for other APIs and devices (Linux): the DRM format
//! modifiers this device imports DMA-BUF with, and buffers whose memory CUDA or another
//! Vulkan device imports.

use super::*;

/// Whether `device` imports DMA-BUF as textures: a Vulkan device on Linux whose driver
/// has the three extensions the import takes (wgpu turns them on wherever they are).
pub fn imports_dmabuf(device: &wgpu::Device) -> bool {
    #[cfg(target_os = "linux")]
    {
        use wgpu::hal::api::Vulkan;
        // SAFETY: only the list of enabled extensions is read.
        unsafe { device.as_hal::<Vulkan>() }.is_some_and(|h| {
            let on = h.enabled_device_extensions();
            [
                ash::khr::external_memory_fd::NAME,
                ash::ext::external_memory_dma_buf::NAME,
                ash::ext::image_drm_format_modifier::NAME,
            ]
            .iter()
            .all(|x| on.contains(x))
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = device;
        false
    }
}

/// The DRM format modifiers `hand`'s Vulkan device imports single-plane DMA-BUF images of
/// `format` with, to read them in a shader (Linux; `Bgra8Unorm` or `Rgba8Unorm`): none
/// where it imports none (another backend, a driver without the extensions).
#[cfg(target_os = "linux")]
pub fn dmabuf_modifiers(hand: &GpuHandIn, format: wgpu::TextureFormat) -> Vec<u64> {
    use ash::vk;
    use wgpu::hal::api::Vulkan;
    if !imports_dmabuf(&hand.device) {
        return Vec::new();
    }
    let vk_format = match format {
        wgpu::TextureFormat::Bgra8Unorm => vk::Format::B8G8R8A8_UNORM,
        wgpu::TextureFormat::Rgba8Unorm => vk::Format::R8G8B8A8_UNORM,
        _ => return Vec::new(),
    };
    // SAFETY: queries of the physical device behind this wgpu device, through its own
    // instance; nothing is created or changed.
    unsafe {
        let Some(hal) = hand.device.as_hal::<Vulkan>() else {
            return Vec::new();
        };
        let instance = hal.shared_instance().raw_instance();
        let pd = hal.raw_physical_device();
        let mut list = vk::DrmFormatModifierPropertiesListEXT::default();
        let mut props = vk::FormatProperties2::default().push_next(&mut list);
        instance.get_physical_device_format_properties2(pd, vk_format, &mut props);
        let n = list.drm_format_modifier_count as usize;
        if n == 0 {
            return Vec::new();
        }
        let mut each = vec![vk::DrmFormatModifierPropertiesEXT::default(); n];
        let mut list = vk::DrmFormatModifierPropertiesListEXT::default()
            .drm_format_modifier_properties(&mut each);
        let mut props = vk::FormatProperties2::default().push_next(&mut list);
        instance.get_physical_device_format_properties2(pd, vk_format, &mut props);
        let n = list.drm_format_modifier_count as usize;
        each.truncate(n);
        each.iter()
            .filter(|m| {
                m.drm_format_modifier_plane_count == 1
                    && m.drm_format_modifier_tiling_features
                        .contains(vk::FormatFeatureFlags::SAMPLED_IMAGE)
            })
            .map(|m| m.drm_format_modifier)
            .collect()
    }
}

/// A buffer of [`exportable_buffer`]'s: `STORAGE`, `COPY_SRC`, `COPY_DST`. Its memory is
/// freed when the buffer is dropped.
#[cfg(target_os = "linux")]
pub struct ExportedBuffer {
    /// The buffer, on the device it was made on.
    pub buffer: wgpu::Buffer,
    /// The same buffer as Vulkan knows it: live while `buffer` is.
    raw: ash::vk::Buffer,
}

/// The memory of an [`ExportedBuffer`], as an importer is told of it.
#[cfg(target_os = "linux")]
pub struct ExportedMemory {
    /// The descriptor: the importer takes it.
    pub fd: std::os::fd::OwnedFd,
    /// The allocation's size.
    pub size: u64,
    /// Vulkan's memory type: another Vulkan device must import it as this one.
    pub memory_type: u32,
}

#[cfg(target_os = "linux")]
impl ExportedBuffer {
    /// What hands the buffer over to the device that imported its memory, once a compute
    /// shader of `hand`'s device (the one it was made on) has written it: submit it after that
    /// work, and wait for it before the other device takes the buffer (as Vulkan has it, from
    /// `QUEUE_FAMILY_EXTERNAL`). Keep this buffer until then: wgpu doesn't see that the
    /// commands use it. Written whole, it needn't be handed back for the next picture.
    pub fn hand_over(&self, hand: &GpuHandIn) -> std::io::Result<wgpu::CommandBuffer> {
        use ash::vk;
        use wgpu::hal::api::Vulkan;
        let not_vulkan = || unsupported("handing a buffer over: not a Vulkan device");
        // SAFETY: the device's calls and its queue's family are read; the calls are used below
        // while `hand` holds the device.
        let (dev, family) = unsafe { hand.device.as_hal::<Vulkan>() }
            .map(|h| (h.raw_device().clone(), h.queue_family_index()))
            .ok_or_else(not_vulkan)?;
        let release = vk::BufferMemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::SHADER_WRITE)
            .dst_access_mask(vk::AccessFlags::empty())
            .src_queue_family_index(family)
            .dst_queue_family_index(vk::QUEUE_FAMILY_EXTERNAL)
            .buffer(self.raw)
            .offset(0)
            .size(vk::WHOLE_SIZE);
        // (An encoder of its own: wgpu's commands and raw ones don't go into one together.)
        let mut enc = hand.device.create_command_encoder(&Default::default());
        // SAFETY: one barrier into a command buffer that wgpu has begun and ends, for a live
        // buffer of this device.
        unsafe {
            enc.as_hal_mut::<Vulkan, _, _>(|e| {
                e.map(|e| {
                    dev.cmd_pipeline_barrier(
                        e.raw_handle(),
                        vk::PipelineStageFlags::COMPUTE_SHADER,
                        vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                        vk::DependencyFlags::empty(),
                        &[],
                        &[release],
                        &[],
                    )
                })
            })
        }
        .ok_or_else(not_vulkan)?;
        Ok(enc.finish())
    }
}

/// A buffer on `hand`'s Vulkan device whose memory another API may import (Linux:
/// `VK_KHR_external_memory_fd`, an opaque descriptor), and that memory.
#[cfg(target_os = "linux")]
pub fn exportable_buffer(
    hand: &GpuHandIn,
    size: u64,
) -> std::io::Result<(ExportedBuffer, ExportedMemory)> {
    use wgpu::hal::api::Vulkan;
    let e = |m: &str| std::io::Error::other(format!("an exportable buffer: {m}"));
    // The device must have the export's extension enabled: without it its calls aren't
    // loaded, and ash's stand-in panics.
    if !vk_share::extension_enabled(&hand.device) {
        return Err(unsupported(
            "an exportable buffer: this GPU device can't export memory \
             (not Vulkan, or VK_KHR_external_memory_fd not enabled)",
        ));
    }
    let made = vk_share::with_vk(&hand.device, |instance, phys, dev| -> std::io::Result<_> {
        // SAFETY: a buffer and its memory made, bound and exported on this device, whose
        // export extension is on (checked above); on a failure `made` destroys them.
        unsafe {
            let made = vk_share::on_memory(
                dev,
                (size, vk_share::USAGE, vk_share::HANDLE),
                |what, r| e(&format!("{what} ({r})")),
                |req| Ok(vk_share::to_export(instance, phys, req)),
                |_, alloc| vk_share::allocate(dev, alloc, None),
            )?
            .ok_or_else(|| e("no device memory for it"))?;
            let fd = vk_share::export_fd(instance, dev, made.mem)?;
            let memory = ExportedMemory {
                fd,
                size: made.size,
                memory_type: made.kind,
            };
            Ok((made.keep(), memory, dev.clone()))
        }
    });
    let ((buf, mem, _), memory, dev) = made.ok_or_else(|| e("not a Vulkan device"))??;
    let free = move || {
        // SAFETY: the buffer and memory made above, this closure's alone, destroyed once:
        // when the wgpu buffer goes.
        unsafe {
            dev.destroy_buffer(buf, None);
            dev.free_memory(mem, None);
        }
    };
    // SAFETY: a buffer of this device, bound to its memory; the wgpu buffer made from it
    // frees both when it goes (the callback), and nothing else holds them.
    unsafe {
        let raw = wgpu::hal::vulkan::Buffer::from_raw_externally_owned(buf, Box::new(free));
        let buffer = hand.device.create_buffer_from_hal::<Vulkan>(
            raw,
            &wgpu::BufferDescriptor {
                label: Some("exported"),
                size,
                usage: wgpu::BufferUsages::STORAGE
                    | wgpu::BufferUsages::COPY_SRC
                    | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            },
        );
        Ok((ExportedBuffer { buffer, raw: buf }, memory))
    }
}
