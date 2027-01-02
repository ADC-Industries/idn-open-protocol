//! A picture on the application's GPU copied straight into a Direct3D 12 encoder's input
//! texture on the same device (spec/extensions/idn-extensions.md §E.27, Windows): a
//! compute pass writes it as NV12, scaled to the encoder's size, into a buffer laid out
//! as Direct3D 12 copies into textures (each plane's placed footprint), and a command
//! list of our own copies that into the texture's two planes, with the transitions the
//! encoder expects (common state before and after), on the application's queue. Nothing
//! comes to the CPU's memory.

use super::nv12::{Nv12At, Nv12Draw};
use crate::d3d12_gpu::{device_of, frame_layout};
use crate::ffi;
use crate::gpu_convert::err;
use idn_open_protocol::gpu::{GpuHandIn, GpuPicture};
use idn_open_protocol::picture::Depth;
use std::io;
use std::mem::ManuallyDrop;
use wgpu::hal::api::Dx12;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::Interface;

pub(crate) struct D3d12Writer {
    hand: GpuHandIn,
    device: ID3D12Device,
    queue: ID3D12CommandQueue,
    draw: Nv12Draw,
    /// The NV12 picture as the copy takes it (grown when a picture needs more).
    staging: Option<wgpu::Buffer>,
    alloc: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    fence: ID3D12Fence,
    value: u64,
    event: HANDLE,
}

// SAFETY: wgpu's types are Send and Sync; the Direct3D 12 objects are free-threaded COM
// objects, used by the writer's owner only (the encoder's thread).
unsafe impl Send for D3d12Writer {}

/// `WaitForSingleObject`'s "no time limit" (`INFINITE`).
const NO_LIMIT_MS: u32 = u32::MAX;

impl Drop for D3d12Writer {
    fn drop(&mut self) {
        // SAFETY: our own fence, event and objects. A copy still running (its wait in
        // `write` ran out, which retires the writer) is waited for with no limit: its
        // allocator, list and staging buffer were freed under the GPU.
        // A wait that fails leaves them leaked, never freed while in use.
        unsafe {
            if self.fence.GetCompletedValue() < self.value {
                let done = self
                    .fence
                    .SetEventOnCompletion(self.value, self.event)
                    .is_ok()
                    && WaitForSingleObject(self.event, NO_LIMIT_MS) == WAIT_OBJECT_0;
                if !done {
                    idn_open_protocol::log::log(
                        "D3D12 encoder: can't wait for its last copy on the GPU; \
                         its buffers are left allocated",
                    );
                    std::mem::forget(self.staging.take());
                    std::mem::forget(self.alloc.clone());
                    std::mem::forget(self.list.clone());
                    std::mem::forget(self.fence.clone());
                    // (The event, still to be signalled, is left open.)
                    return;
                }
            }
            let _ = CloseHandle(self.event);
        }
    }
}

fn d3d<T>(r: windows::core::Result<T>, what: &str) -> io::Result<T> {
    r.map_err(|e| err(format!("{what}: {e}")))
}

/// A transition of all of `res`'s subresources.
fn transition(
    res: &ID3D12Resource,
    before: D3D12_RESOURCE_STATES,
    after: D3D12_RESOURCE_STATES,
) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                pResource: ManuallyDrop::new(Some(res.clone())),
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: before,
                StateAfter: after,
            }),
        },
    }
}

/// Releases the resource reference a barrier holds.
fn release(b: D3D12_RESOURCE_BARRIER) {
    // SAFETY: a transition barrier made by `transition`, its reference ours.
    unsafe {
        let mut t = ManuallyDrop::into_inner(b.Anonymous.Transition);
        ManuallyDrop::drop(&mut t.pResource);
    }
}

impl D3d12Writer {
    /// On `hand`'s device, which must be on Direct3D 12.
    pub(crate) fn new(hand: &GpuHandIn) -> io::Result<D3d12Writer> {
        let device =
            device_of(hand).ok_or_else(|| err("the application's GPU isn't on Direct3D 12"))?;
        // SAFETY: the queue's interface cloned (reference counted), used while it lives.
        let queue = unsafe { hand.queue.as_hal::<Dx12>() }
            .map(|q| q.as_raw().clone())
            .ok_or_else(|| err("the application's queue isn't on Direct3D 12"))?;
        // SAFETY: Direct3D 12 calls on a live device.
        unsafe {
            let alloc: ID3D12CommandAllocator = d3d(
                device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT),
                "command allocator",
            )?;
            let list: ID3D12GraphicsCommandList = d3d(
                device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None),
                "command list",
            )?;
            d3d(list.Close(), "command list")?;
            let fence: ID3D12Fence = d3d(device.CreateFence(0, D3D12_FENCE_FLAG_NONE), "fence")?;
            let event = d3d(CreateEventW(None, false, false, None), "event")?;
            Ok(D3d12Writer {
                hand: hand.clone(),
                device,
                queue,
                draw: Nv12Draw::new(hand, Depth::Eight),
                staging: None,
                alloc,
                list,
                fence,
                value: 0,
                event,
            })
        }
    }

    /// `pic` copied into the encoder's input `hw` (a Direct3D 12 NV12 texture on this
    /// device) of `size`, the GPU done with it on return.
    pub(crate) fn write(
        &mut self,
        hw: &ffi::Frame,
        pic: &GpuPicture,
        (dw, dh): (usize, usize),
    ) -> io::Result<()> {
        let (dw, dh) = (dw as u32, dh as u32);
        // SAFETY: FFmpeg's frame and its texture are live while `hw` is; the GPU's work
        // on them is waited for before this returns.
        unsafe {
            let at = (*hw.0).data[0] as *const u8;
            if at.is_null() {
                return Err(err("an encoder surface without its texture"));
            }
            let layout = frame_layout();
            let tex_ptr = *(at as *const *mut std::ffi::c_void);
            let index = match layout.subresource {
                Some(o) => (*(at.add(o) as *const i32)).max(0) as u32,
                None => 0,
            };
            let texture = ID3D12Resource::from_raw_borrowed(&tex_ptr)
                .ok_or_else(|| err("an encoder surface without its texture"))?
                .clone();
            let desc = texture.GetDesc();
            let layers = u32::from(desc.DepthOrArraySize).max(1);
            // Plane 0 (Y) and plane 1 (CbCr) of slice `index`.
            let subs = [index, index + layers];
            let mut fp = [D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); 2];
            let mut total = 0u64;
            for (k, &s) in subs.iter().enumerate() {
                let base = if k == 0 {
                    0
                } else {
                    total.next_multiple_of(u64::from(D3D12_TEXTURE_DATA_PLACEMENT_ALIGNMENT))
                };
                let mut bytes = 0u64;
                self.device.GetCopyableFootprints(
                    &desc,
                    s,
                    1,
                    base,
                    Some(&mut fp[k]),
                    None,
                    None,
                    Some(&mut bytes),
                );
                total = base + bytes;
            }
            let size = total.next_multiple_of(4);
            if self.staging.as_ref().is_none_or(|b| b.size() < size) {
                self.staging = Some(self.hand.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("into the encoder (D3D12)"),
                    size,
                    usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
                    mapped_at_creation: false,
                }));
            }
            let staging = self.staging.as_ref().expect("made above");
            let at = Nv12At {
                ypitch: fp[0].Footprint.RowPitch,
                uvoff: fp[1].Offset as u32,
                uvpitch: fp[1].Footprint.RowPitch,
            };
            self.draw.draw(pic, staging, (dw, dh), at)?;
            // The copy into the texture's planes, on the application's queue.
            let src = staging
                .as_hal::<Dx12>()
                .map(|b| b.raw_resource().clone())
                .ok_or_else(|| err("the staging buffer isn't on Direct3D 12"))?;
            // The last copy done (one that ran past its wait retired this writer, but
            // never reset a list the GPU still runs).
            if self.fence.GetCompletedValue() < self.value {
                return Err(err("the previous copy is still running"));
            }
            d3d(self.alloc.Reset(), "command allocator")?;
            d3d(self.list.Reset(&self.alloc, None), "command list")?;
            let to_copy = transition(
                &texture,
                D3D12_RESOURCE_STATE_COMMON,
                D3D12_RESOURCE_STATE_COPY_DEST,
            );
            self.list.ResourceBarrier(std::slice::from_ref(&to_copy));
            for (k, &s) in subs.iter().enumerate() {
                let dst = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: ManuallyDrop::new(Some(texture.clone())),
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                        SubresourceIndex: s,
                    },
                };
                let from = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: ManuallyDrop::new(Some(src.clone())),
                    Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                        PlacedFootprint: fp[k],
                    },
                };
                self.list.CopyTextureRegion(&dst, 0, 0, 0, &from, None);
                drop(ManuallyDrop::into_inner(dst.pResource));
                drop(ManuallyDrop::into_inner(from.pResource));
            }
            let back = transition(
                &texture,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_COMMON,
            );
            self.list.ResourceBarrier(std::slice::from_ref(&back));
            release(to_copy);
            release(back);
            d3d(self.list.Close(), "command list")?;
            let list: ID3D12CommandList = d3d(self.list.cast(), "command list")?;
            self.queue.ExecuteCommandLists(&[Some(list)]);
            self.value += 1;
            d3d(self.queue.Signal(&self.fence, self.value), "fence")?;
            if self.fence.GetCompletedValue() < self.value {
                d3d(
                    self.fence.SetEventOnCompletion(self.value, self.event),
                    "fence",
                )?;
                // Not done in 2 s: an error (the writer retired, pictures read back), not
                // a half-copied picture encoded.
                if WaitForSingleObject(self.event, 2000) != WAIT_OBJECT_0 {
                    return Err(err("the copy didn't finish within 2 s"));
                }
            }
        }
        Ok(())
    }
}
