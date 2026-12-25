//! Exporting and importing memory between programs: Vulkan (Linux, Windows), Direct3D 12 (Windows).

use super::*;

/// What keeps an exported slot's memory reachable by its name: Linux, its descriptor,
/// handed out by this process's share server; Windows, its named handle. Never read:
/// held for what dropping it does (closing the descriptor or handle), hence the allows.
pub(super) enum Keep {
    #[cfg(target_os = "linux")]
    Fd(#[allow(dead_code)] idn_common::shm::SharedFd),
    #[cfg(windows)]
    Handle(#[allow(dead_code)] win::Named),
}

/// A slot's memory as exported: its name, what keeps it, and what an importer needs to
/// allocate alike (Vulkan's memory type and size; 0 for Direct3D 12).
pub(super) struct Exported {
    pub(super) name: String,
    pub(super) keep: Keep,
    pub(super) memory_type: u32,
    pub(super) alloc_size: u64,
}

#[cfg(any(target_os = "linux", windows))]
pub(super) mod vk_share {
    use super::*;
    use ash::vk;
    use wgpu::hal::api::Vulkan;

    #[cfg(target_os = "linux")]
    pub(in crate::gpu) const HANDLE: vk::ExternalMemoryHandleTypeFlags =
        vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD;
    #[cfg(windows)]
    pub(in crate::gpu) const HANDLE: vk::ExternalMemoryHandleTypeFlags =
        vk::ExternalMemoryHandleTypeFlags::OPAQUE_WIN32;
    #[cfg(target_os = "linux")]
    const EXTENSION: &std::ffi::CStr = ash::khr::external_memory_fd::NAME;
    #[cfg(windows)]
    const EXTENSION: &std::ffi::CStr = ash::khr::external_memory_win32::NAME;

    pub(in crate::gpu) const USAGE: vk::BufferUsageFlags = vk::BufferUsageFlags::from_raw(
        vk::BufferUsageFlags::TRANSFER_SRC.as_raw()
            | vk::BufferUsageFlags::TRANSFER_DST.as_raw()
            | vk::BufferUsageFlags::STORAGE_BUFFER.as_raw(),
    );

    pub(super) fn vk_err(what: &str) -> impl Fn(vk::Result) -> io::Error + '_ {
        move |e| io::Error::other(format!("gpu/1: {what}: {e}"))
    }

    /// Runs `f` with the device's Vulkan instance, physical and logical devices; `None` when
    /// the device isn't on Vulkan.
    pub(in crate::gpu) fn with_vk<T>(
        device: &wgpu::Device,
        f: impl FnOnce(&ash::Instance, vk::PhysicalDevice, &ash::Device) -> T,
    ) -> Option<T> {
        // SAFETY: the raw handles are used only while the hal device is held, and nothing
        // made through them outlives the wgpu objects wrapping it.
        let hal = unsafe { device.as_hal::<Vulkan>() }?;
        Some(f(
            hal.shared_instance().raw_instance(),
            hal.raw_physical_device(),
            hal.raw_device(),
        ))
    }

    pub(super) fn device_id(device: &wgpu::Device) -> Option<String> {
        with_vk(device, |instance, phys, _| {
            let mut id = vk::PhysicalDeviceIDProperties::default();
            let mut p2 = vk::PhysicalDeviceProperties2::default().push_next(&mut id);
            // SAFETY: a physical device of this instance; Vulkan 1.1 (wgpu's minimum).
            unsafe { instance.get_physical_device_properties2(phys, &mut p2) };
            idn_common::hex::hex(&[id.device_uuid, id.driver_uuid].concat())
        })
    }

    pub(in crate::gpu) fn extension_enabled(device: &wgpu::Device) -> bool {
        // SAFETY: only the list of enabled extensions is read.
        unsafe { device.as_hal::<Vulkan>() }
            .is_some_and(|h| h.enabled_device_extensions().contains(&EXTENSION))
    }

    /// Whether the device can export and import buffers as this system's handles.
    pub(in crate::gpu) fn can_share(device: &wgpu::Device) -> bool {
        extension_enabled(device)
            && with_vk(device, |instance, phys, _| {
                let info = vk::PhysicalDeviceExternalBufferInfo::default()
                    .usage(USAGE)
                    .handle_type(HANDLE);
                let mut props = vk::ExternalBufferProperties::default();
                // SAFETY: a physical device of this instance.
                unsafe {
                    instance.get_physical_device_external_buffer_properties(phys, &info, &mut props)
                };
                let m = props.external_memory_properties;
                m.external_memory_features.contains(
                    vk::ExternalMemoryFeatureFlags::EXPORTABLE
                        | vk::ExternalMemoryFeatureFlags::IMPORTABLE,
                ) && m.compatible_handle_types.contains(HANDLE)
            })
            .unwrap_or(false)
    }

    /// A buffer bound to memory of its own that is shared with something else (exported to
    /// it, or imported from it), both destroyed when dropped: a failure on the way leaves
    /// nothing. [`keep`](Self::keep) hands them on.
    pub(in crate::gpu) struct OnMemory<'d> {
        dev: &'d ash::Device,
        buf: vk::Buffer,
        /// (Null until allocated.)
        pub(in crate::gpu) mem: vk::DeviceMemory,
        /// The memory's type and size.
        pub(in crate::gpu) kind: u32,
        pub(in crate::gpu) size: u64,
    }

    impl OnMemory<'_> {
        /// The buffer, its memory and the memory's size: the caller's to destroy from here.
        pub(in crate::gpu) fn keep(self) -> (vk::Buffer, vk::DeviceMemory, u64) {
            let kept = (self.buf, self.mem, self.size);
            std::mem::forget(self);
            kept
        }
    }

    impl Drop for OnMemory<'_> {
        fn drop(&mut self) {
            // SAFETY: made on this device by `on_memory`, not handed on (`keep` forgets
            // this), and never used by the GPU; null memory is freed as nothing.
            unsafe {
                self.dev.destroy_buffer(self.buf, None);
                self.dev.free_memory(self.mem, None);
            }
        }
    }

    /// The first memory type of `bits` that is the GPU's own.
    ///
    /// # Safety
    /// `phys` is a physical device of `instance`.
    unsafe fn device_local(
        instance: &ash::Instance,
        phys: vk::PhysicalDevice,
        bits: u32,
    ) -> Option<u32> {
        // SAFETY: a plain query, of this fn's contract.
        let props = unsafe { instance.get_physical_device_memory_properties(phys) };
        props
            .memory_types_as_slice()
            .iter()
            .zip(0u32..)
            .find(|(m, i)| {
                bits & (1 << i) != 0
                    && m.property_flags
                        .contains(vk::MemoryPropertyFlags::DEVICE_LOCAL)
            })
            .map(|(_, i)| i)
    }

    /// Memory of the GPU's own for an exported buffer, as `req` asks: its type and size, for
    /// [`on_memory`]'s `choose`.
    ///
    /// # Safety
    /// As [`device_local`].
    pub(in crate::gpu) unsafe fn to_export(
        instance: &ash::Instance,
        phys: vk::PhysicalDevice,
        req: vk::MemoryRequirements,
    ) -> Option<(u32, u64)> {
        // SAFETY: this fn's contract.
        let kind = unsafe { device_local(instance, phys, req.memory_type_bits) }?;
        Some((kind, req.size))
    }

    /// A buffer of `bytes` for `usage` on memory shared as `handle`: the one way every
    /// exported or imported buffer is made. `choose` picks the memory's type and size for
    /// what the buffer needs (`None`: none fits, and nothing is made); `allocate` allocates
    /// it, given the buffer and the allocation to add the export's or import's part to.
    /// `err` names a failure of the other steps.
    ///
    /// # Safety
    /// `handle` is one the device shares buffers as, and `allocate` returns memory of `dev`
    /// allocated as the info it is given says, of its own (nothing else frees it).
    pub(in crate::gpu) unsafe fn on_memory<'d>(
        dev: &'d ash::Device,
        (bytes, usage, handle): (u64, vk::BufferUsageFlags, vk::ExternalMemoryHandleTypeFlags),
        err: impl Fn(&'static str, vk::Result) -> io::Error,
        choose: impl FnOnce(vk::MemoryRequirements) -> io::Result<Option<(u32, u64)>>,
        allocate: impl FnOnce(vk::Buffer, vk::MemoryAllocateInfo<'_>) -> io::Result<vk::DeviceMemory>,
    ) -> io::Result<Option<OnMemory<'d>>> {
        let mut ext = vk::ExternalMemoryBufferCreateInfo::default().handle_types(handle);
        let info = vk::BufferCreateInfo::default()
            .size(bytes)
            .usage(usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .push_next(&mut ext);
        // SAFETY: Vulkan calls on this device, each result checked; from here `made` owns
        // the buffer, and the memory once there is some.
        unsafe {
            let buf = dev
                .create_buffer(&info, None)
                .map_err(|e| err("a buffer", e))?;
            let mut made = OnMemory {
                dev,
                buf,
                mem: vk::DeviceMemory::null(),
                kind: 0,
                size: 0,
            };
            let Some((kind, size)) = choose(dev.get_buffer_memory_requirements(buf))? else {
                return Ok(None);
            };
            (made.kind, made.size) = (kind, size);
            let alloc = vk::MemoryAllocateInfo::default()
                .allocation_size(size)
                .memory_type_index(kind);
            made.mem = allocate(buf, alloc)?;
            dev.bind_buffer_memory(buf, made.mem, 0)
                .map_err(|e| err("binding memory", e))?;
            Ok(Some(made))
        }
    }

    /// `alloc` allocated: exportable, or `given`'s memory imported (the descriptor is
    /// Vulkan's once that succeeds, else closed here).
    ///
    /// # Safety
    /// `alloc` is valid on `dev`, which has [`EXTENSION`] on.
    #[cfg(target_os = "linux")]
    pub(in crate::gpu) unsafe fn allocate(
        dev: &ash::Device,
        alloc: vk::MemoryAllocateInfo<'_>,
        given: Option<std::os::fd::OwnedFd>,
    ) -> io::Result<vk::DeviceMemory> {
        use std::os::fd::{AsRawFd, IntoRawFd};
        let Some(fd) = given else {
            let mut export = vk::ExportMemoryAllocateInfo::default().handle_types(HANDLE);
            // SAFETY: this fn's contract.
            return unsafe { dev.allocate_memory(&alloc.push_next(&mut export), None) }
                .map_err(vk_err("memory"));
        };
        let mut import = vk::ImportMemoryFdInfoKHR::default()
            .handle_type(HANDLE)
            .fd(fd.as_raw_fd());
        // SAFETY: this fn's contract; the descriptor is open (ours).
        let mem = unsafe { dev.allocate_memory(&alloc.push_next(&mut import), None) }
            .map_err(vk_err("memory"))?;
        // Taken by the import: not ours to close any more.
        let _ = fd.into_raw_fd();
        Ok(mem)
    }

    /// `mem`'s descriptor, for an importer.
    ///
    /// # Safety
    /// `mem` was allocated exportable on `dev`, a device of `instance` with [`EXTENSION`] on.
    #[cfg(target_os = "linux")]
    pub(in crate::gpu) unsafe fn export_fd(
        instance: &ash::Instance,
        dev: &ash::Device,
        mem: vk::DeviceMemory,
    ) -> io::Result<std::os::fd::OwnedFd> {
        use std::os::fd::{FromRawFd, OwnedFd};
        let x = ash::khr::external_memory_fd::Device::new(instance, dev);
        let info = vk::MemoryGetFdInfoKHR::default()
            .memory(mem)
            .handle_type(HANDLE);
        // SAFETY: this fn's contract; the descriptor given back is a new one, ours.
        unsafe {
            x.get_memory_fd(&info)
                .map(|fd| OwnedFd::from_raw_fd(fd))
                .map_err(vk_err("exporting memory"))
        }
    }

    /// Memory to import: its name, the exporter's memory type and allocation size.
    type Import<'a> = (&'a str, u32, u64);

    /// A buffer of `bytes` whose memory is exportable (`import: None`) or imported, with
    /// the memory type and size the exporter used.
    pub(super) fn make(
        device: &wgpu::Device,
        bytes: u64,
        import: Option<Import>,
    ) -> io::Result<(wgpu::Buffer, Option<Exported>)> {
        if !extension_enabled(device) {
            return Err(unsupported(
                "this GPU can't share memory with other programs",
            ));
        }
        // The memory's own reference to hand over (Linux, a descriptor: fetched before
        // the allocation takes it; Windows, a name).
        #[cfg(target_os = "linux")]
        let given = match import {
            Some((name, ..)) => Some(idn_common::shm::fetch_fd(name)?),
            None => None,
        };
        #[cfg(windows)]
        let export_name = super::win::fresh_name("idn-gpu");
        let made = with_vk(device, |instance, phys, dev| -> io::Result<_> {
            // SAFETY: Vulkan calls on this device, whose sharing extension is on (checked
            // above), each result checked; `made` destroys what was made should a step fail.
            unsafe {
                let made = on_memory(
                    dev,
                    (bytes, USAGE, HANDLE),
                    |what, e| vk_err(what)(e),
                    |req| {
                        let Some((kind, size)) = (match &import {
                            Some((_, kind, size)) => Some((*kind, *size)),
                            None => to_export(instance, phys, req),
                        }) else {
                            return Ok(None);
                        };
                        if kind >= 32 || req.memory_type_bits & (1 << kind) == 0 || size < req.size
                        {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "gpu/1: the offered memory doesn't fit this GPU's buffer",
                            ));
                        }
                        Ok(Some((kind, size)))
                    },
                    |buf, alloc| {
                        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().buffer(buf);
                        let alloc = alloc.push_next(&mut dedicated);
                        #[cfg(target_os = "linux")]
                        {
                            allocate(dev, alloc, given)
                        }
                        #[cfg(windows)]
                        {
                            // Exported under a name of this session's (`Local\…`); imported by it.
                            let wide = super::win::wide(match &import {
                                Some((name, ..)) => name,
                                None => &export_name,
                            });
                            let mut export =
                                vk::ExportMemoryAllocateInfo::default().handle_types(HANDLE);
                            let mut export_name_info =
                                vk::ExportMemoryWin32HandleInfoKHR::default()
                                    .dw_access(super::win::GENERIC_ALL)
                                    .name(wide.as_ptr());
                            let mut import_info = vk::ImportMemoryWin32HandleInfoKHR::default()
                                .handle_type(HANDLE)
                                .name(wide.as_ptr());
                            let alloc = if import.is_some() {
                                alloc.push_next(&mut import_info)
                            } else {
                                alloc
                                    .push_next(&mut export)
                                    .push_next(&mut export_name_info)
                            };
                            dev.allocate_memory(&alloc, None).map_err(vk_err("memory"))
                        }
                    },
                )?
                .ok_or_else(|| unsupported("no device memory to share"))?;
                let exported = if import.is_some() {
                    None
                } else {
                    #[cfg(target_os = "linux")]
                    let (name, keep) = {
                        let fd = export_fd(instance, dev, made.mem)?;
                        let sh = idn_common::shm::SharedFd::new("idn-gpu", fd)?;
                        (sh.name().to_owned(), Keep::Fd(sh))
                    };
                    #[cfg(windows)]
                    let (name, keep) = {
                        let x = ash::khr::external_memory_win32::Device::new(instance, dev);
                        let h = x
                            .get_memory_win32_handle(
                                &vk::MemoryGetWin32HandleInfoKHR::default()
                                    .memory(made.mem)
                                    .handle_type(HANDLE),
                            )
                            .map_err(vk_err("exporting memory"))?;
                        // The handle keeps the name: open while the slot is offered.
                        (export_name.clone(), Keep::Handle(super::win::Named(h)))
                    };
                    Some(Exported {
                        name,
                        keep,
                        memory_type: made.kind,
                        alloc_size: made.size,
                    })
                };
                Ok((made.keep(), exported))
            }
        })
        .ok_or_else(|| unsupported("not a Vulkan device"))??;
        let ((buf, mem, size), exported) = made;
        // SAFETY: the buffer and its memory are this device's, bound, and from here owned by
        // wgpu, which destroys and frees them when the buffer goes.
        let buffer = unsafe {
            let hal = wgpu::hal::vulkan::Buffer::from_raw_managed(buf, mem, 0, size);
            device.create_buffer_from_hal::<Vulkan>(hal, &slot_descriptor(bytes))
        };
        Ok((buffer, exported))
    }

    pub(super) fn export(
        device: &wgpu::Device,
        bytes: u64,
    ) -> io::Result<(wgpu::Buffer, Exported)> {
        let (b, e) = make(device, bytes, None)?;
        Ok((
            b,
            e.ok_or_else(|| io::Error::other("gpu/1: nothing exported"))?,
        ))
    }

    pub(super) fn import(
        device: &wgpu::Device,
        name: &str,
        bytes: u64,
        memory_type: u32,
        alloc_size: u64,
    ) -> io::Result<wgpu::Buffer> {
        make(device, bytes, Some((name, memory_type, alloc_size))).map(|(b, _)| b)
    }
}

/// A slot buffer's description, either side.
pub(super) fn slot_descriptor(bytes: u64) -> wgpu::BufferDescriptor<'static> {
    wgpu::BufferDescriptor {
        label: Some("gpu/1 slot"),
        size: bytes,
        usage: wgpu::BufferUsages::COPY_SRC
            | wgpu::BufferUsages::COPY_DST
            | wgpu::BufferUsages::STORAGE,
        mapped_at_creation: false,
    }
}

/// Windows: names in the session's namespace, and Direct3D 12's shared buffers.
#[cfg(windows)]
pub(super) mod win {
    use super::*;
    use wgpu::hal::api::Dx12;
    use windows::Win32::Foundation::{CloseHandle, GENERIC_ALL as GA, HANDLE};
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};
    use windows::core::PCWSTR;

    pub(super) const GENERIC_ALL: u32 = GA.0;

    /// A named handle, closed when dropped (the name lives while a handle to it is open).
    pub(in crate::gpu) struct Named(pub(super) isize);

    impl Drop for Named {
        fn drop(&mut self) {
            // SAFETY: a handle this program opened and owns.
            unsafe {
                let _ = CloseHandle(HANDLE(self.0 as *mut std::ffi::c_void));
            }
        }
    }

    /// `Local\PREFIX-` and 16 random hex digits: this session's, and not guessable.
    pub(super) fn fresh_name(prefix: &str) -> String {
        use std::hash::{BuildHasher, Hasher};
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u128(idn_common::epoch::now().as_nanos());
        format!("Local\\{prefix}-{:016x}", h.finish())
    }

    /// A name as this module makes them.
    pub(super) fn valid_name(n: &str) -> bool {
        n.strip_prefix("Local\\idn-gpu-")
            .is_some_and(|r| r.len() == 16 && r.chars().all(|c| c.is_ascii_hexdigit()))
    }

    // The shared copy.
    pub(super) use idn_common::win::wide;

    pub(super) fn d3d<T>(r: windows::core::Result<T>, what: &str) -> io::Result<T> {
        r.map_err(|e| io::Error::other(format!("gpu/1: {what}: {e}")))
    }

    /// The device's Direct3D 12 device, when it is on Direct3D 12.
    pub(super) fn raw(device: &wgpu::Device) -> Option<ID3D12Device> {
        // SAFETY: the interface is cloned (a reference counted), used while the device lives.
        unsafe { device.as_hal::<Dx12>() }.map(|h| h.raw_device().clone())
    }

    pub(super) fn device_id(device: &wgpu::Device) -> Option<String> {
        let d = raw(device)?;
        // SAFETY: a plain query of a live device.
        let luid = unsafe { d.GetAdapterLuid() };
        Some(format!(
            "d3d12-{:08x}{:08x}",
            luid.HighPart as u32, luid.LowPart
        ))
    }

    pub(super) fn wrap(device: &wgpu::Device, res: ID3D12Resource, bytes: u64) -> wgpu::Buffer {
        // SAFETY: a buffer resource of this device, of `bytes` bytes; wgpu owns it from here
        // (buffers go back to the common state at the end of each submission).
        unsafe {
            let hal = wgpu::hal::dx12::Device::buffer_from_raw(res, bytes, None);
            device.create_buffer_from_hal::<Dx12>(hal, &slot_descriptor(bytes))
        }
    }

    pub(super) fn export(
        device: &wgpu::Device,
        bytes: u64,
    ) -> io::Result<(wgpu::Buffer, Exported)> {
        let d = raw(device).ok_or_else(|| unsupported("not a Direct3D 12 device"))?;
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Alignment: 0,
            Width: bytes,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_UNKNOWN,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        };
        let mut res: Option<ID3D12Resource> = None;
        // SAFETY: Direct3D 12 calls on a live device, results checked.
        unsafe {
            d3d(
                d.CreateCommittedResource(
                    &heap,
                    D3D12_HEAP_FLAG_SHARED,
                    &desc,
                    D3D12_RESOURCE_STATE_COMMON,
                    None,
                    &mut res,
                ),
                "a shared buffer",
            )?;
        }
        let res = res.ok_or_else(|| io::Error::other("gpu/1: no buffer"))?;
        let name = fresh_name("idn-gpu");
        let w = wide(&name);
        // SAFETY: as above; the handle is ours to close.
        let h = unsafe {
            d3d(
                d.CreateSharedHandle(&res, None, GENERIC_ALL, PCWSTR(w.as_ptr())),
                "sharing a buffer",
            )?
        };
        Ok((
            wrap(device, res, bytes),
            Exported {
                name,
                keep: Keep::Handle(Named(h.0 as isize)),
                memory_type: 0,
                alloc_size: 0,
            },
        ))
    }

    pub(super) fn import(
        device: &wgpu::Device,
        name: &str,
        bytes: u64,
    ) -> io::Result<wgpu::Buffer> {
        let d = raw(device).ok_or_else(|| unsupported("not a Direct3D 12 device"))?;
        let w = wide(name);
        // SAFETY: as above; the handle is closed once the resource is open.
        let res = unsafe {
            let h = d3d(
                d.OpenSharedHandleByName(PCWSTR(w.as_ptr()), GENERIC_ALL),
                "opening a shared buffer",
            )?;
            let _closer = Named(h.0 as isize);
            let mut res: Option<ID3D12Resource> = None;
            d3d(d.OpenSharedHandle(h, &mut res), "opening a shared buffer")?;
            res.ok_or_else(|| io::Error::other("gpu/1: no buffer"))?
        };
        // SAFETY: a plain query of the resource.
        if unsafe { res.GetDesc() }.Width < bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "gpu/1: the shared buffer is smaller than offered",
            ));
        }
        Ok(wrap(device, res, bytes))
    }
}

/// The device's identity for "the same GPU": on Vulkan its device and driver UUIDs (64 hex
/// digits), on Direct3D 12 `d3d12-` and its adapter's LUID. Two programs share pictures on
/// the GPU only when theirs are equal (so one on Vulkan and one on Direct3D 12 don't).
pub fn device_id(device: &wgpu::Device) -> Option<String> {
    #[cfg(any(target_os = "linux", windows))]
    if let Some(id) = vk_share::device_id(device) {
        return Some(id);
    }
    #[cfg(windows)]
    if let Some(id) = win::device_id(device) {
        return Some(id);
    }
    let _ = device;
    None
}

/// One exported slot of `bytes` on `device`.
pub(super) fn export(device: &wgpu::Device, bytes: u64) -> io::Result<(wgpu::Buffer, Exported)> {
    #[cfg(windows)]
    if device_id(device).is_some_and(|i| i.starts_with("d3d12-")) {
        return win::export(device, bytes);
    }
    #[cfg(any(target_os = "linux", windows))]
    {
        if !vk_share::can_share(device) {
            return Err(unsupported("this GPU can't share memory between programs"));
        }
        vk_share::export(device, bytes)
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = (device, bytes);
        Err(unsupported("gpu/1: not on this system yet"))
    }
}

/// Slot `name` as offered, imported on `device`.
pub(super) fn import(
    device: &wgpu::Device,
    name: &str,
    bytes: u64,
    memory_type: u32,
    alloc_size: u64,
) -> io::Result<wgpu::Buffer> {
    #[cfg(windows)]
    {
        if !win::valid_name(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "gpu/1: a slot's name",
            ));
        }
        if device_id(device).is_some_and(|i| i.starts_with("d3d12-")) {
            return win::import(device, name, bytes);
        }
    }
    #[cfg(any(target_os = "linux", windows))]
    {
        vk_share::import(device, name, bytes, memory_type, alloc_size)
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = (device, name, bytes, memory_type, alloc_size);
        Err(unsupported("gpu/1: not on this system yet"))
    }
}
