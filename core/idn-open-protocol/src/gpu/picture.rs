//! A picture on the GPU (a buffer and its planes): copying a plane into a texture, reading it back; the devices' keys and the buffers pictures are made in.

use super::*;
use idn_common::sync::LockOk as _;

/// A picture handed over on the GPU: its planes in `buffer` (a copy of the sender's slot,
/// the receiver's own), laid out as [`slot_layout`] lays them.
#[derive(Clone, Debug)]
pub struct GpuPicture {
    /// The planes' buffer (`COPY_SRC`, `STORAGE`), the receiver's own.
    pub buffer: std::sync::Arc<wgpu::Buffer>,
    /// Where each plane is in it: Y, Cb, Cr (and alpha).
    pub planes: Vec<PlaneAt>,
}

impl GpuPicture {
    /// Copies plane `k` into `texture` (an R8 texture of its size, `COPY_DST`).
    pub fn copy_plane(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        k: usize,
        texture: &wgpu::Texture,
    ) {
        let p = self.planes[k];
        encoder.copy_buffer_to_texture(
            wgpu::TexelCopyBufferInfo {
                buffer: &self.buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: p.offset,
                    bytes_per_row: Some(p.row_bytes),
                    rows_per_image: Some(p.height),
                },
            },
            texture.as_image_copy(),
            wgpu::Extent3d {
                width: p.width,
                height: p.height,
                depth_or_array_layers: 1,
            },
        );
    }

    /// The planes read back into CPU memory (packed rows), for what needs them there (a
    /// recording): a copy to a mapped buffer, waited for. For one picture; who reads one
    /// after another: [`read_planes_kept`](Self::read_planes_kept).
    pub fn read_planes(&self, hand: &GpuHandIn) -> io::Result<Vec<Vec<u8>>> {
        self.read_planes_kept(hand, &ReadBuffers::default())
    }

    /// [`read_planes`](Self::read_planes) through a buffer of this size from the last ones
    /// used, in `kept`, else a new one, kept there for the next picture (each picture made
    /// and mapped its own: 16 MB at 4K, every frame of a recording or an HDR display).
    pub fn read_planes_kept(
        &self,
        hand: &GpuHandIn,
        kept: &ReadBuffers,
    ) -> io::Result<Vec<Vec<u8>>> {
        let size = self.buffer.size();
        let key = device_key(&hand.device);
        let down = kept.take(key, size).unwrap_or_else(|| {
            hand.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("gpu/1 read back"),
                size,
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        });
        // Only as far as the planes reach: a pool's buffer is the whole slot, often more
        // than the picture takes.
        let used = self
            .planes
            .iter()
            .map(|p| p.offset + u64::from(p.row_bytes) * u64::from(p.height))
            .max()
            .unwrap_or(size)
            .next_multiple_of(wgpu::COPY_BUFFER_ALIGNMENT)
            .min(size);
        let mut enc = hand.device.create_command_encoder(&Default::default());
        enc.copy_buffer_to_buffer(&self.buffer, 0, &down, 0, used);
        let sub = hand.queue.submit([enc.finish()]);
        map_read(&hand.device, down.slice(..used), sub).map_err(|e| {
            io::Error::other(format!("gpu/1: the picture could not be read back ({e})"))
        })?;
        let data = down
            .slice(..used)
            .get_mapped_range()
            .map_err(|e| io::Error::other(format!("gpu/1 read back: {e}")))?;
        let planes = self
            .planes
            .iter()
            .map(|p| {
                let (w, r) = (p.width as usize, p.row_bytes as usize);
                let mut out = Vec::with_capacity(w * p.height as usize);
                for y in 0..p.height as usize {
                    let at = p.offset as usize + y * r;
                    out.extend_from_slice(&data[at..at + w]);
                }
                out
            })
            .collect();
        drop(data);
        down.unmap();
        kept.give(key, down);
        Ok(planes)
    }
}

/// Read-back buffers for [`GpuPicture::read_planes_kept`], held by whoever reads picture
/// after picture and gone with it, or once unused for a few seconds: looked at whenever one
/// is taken, and by [`let_go_unused`](Self::let_go_unused). (They were the process's: up to
/// four large buffers, and through them the GPU device, stayed after the device was closed
/// or lost.)
#[derive(Default)]
pub struct ReadBuffers(std::sync::Mutex<Vec<KeptBuffer>>);

/// A buffer kept: its device's key, and when it was last used.
type KeptBuffer = (u64, wgpu::Buffer, std::time::Instant);

impl ReadBuffers {
    /// Most kept: a source's whole picture and its smaller copies, and one more reader.
    const KEPT: usize = 4;
    /// One unused for this long is let go.
    const KEPT_FOR: std::time::Duration = std::time::Duration::from_secs(5);

    /// Lets go of the buffers unused for a few seconds: for an owner that may read no more
    /// pictures for a while, from something it does regularly anyway.
    pub fn let_go_unused(&self) {
        self.0
            .lock_ok()
            .retain(|(_, _, used)| used.elapsed() < Self::KEPT_FOR);
    }

    /// One of `size` bytes on the device with `key`, if there is; those of another device
    /// and those unused for a while let go.
    fn take(&self, key: Option<u64>, size: u64) -> Option<wgpu::Buffer> {
        let mut kept = self.0.lock_ok();
        kept.retain(|(d, _, used)| Some(*d) == key && used.elapsed() < Self::KEPT_FOR);
        let k = kept.iter().position(|(_, b, _)| b.size() == size)?;
        Some(kept.swap_remove(k).1)
    }

    /// `buffer` kept for the next picture; those of another device let go.
    fn give(&self, key: Option<u64>, buffer: wgpu::Buffer) {
        let Some(key) = key else { return };
        let mut kept = self.0.lock_ok();
        kept.retain(|(d, _, _)| *d == key);
        if kept.len() >= Self::KEPT {
            kept.remove(0);
        }
        kept.push((key, buffer, std::time::Instant::now()));
    }
}

/// The device's native handle (Vulkan's `VkDevice`, Direct3D 12's `ID3D12Device`), which
/// tells devices apart across the process. `wgpu::Device`'s own equality compares ids
/// that start again in each wgpu instance: a process with two (OBS's plugin, the tests)
/// was handed another device's buffers. `None` elsewhere: nothing pooled.
pub fn device_key(device: &wgpu::Device) -> Option<u64> {
    #[cfg(any(target_os = "linux", windows))]
    {
        use ash::vk::Handle;
        // SAFETY: only the handle's value is read.
        if let Some(h) = unsafe { device.as_hal::<wgpu::hal::api::Vulkan>() } {
            return Some(h.raw_device().handle().as_raw());
        }
    }
    #[cfg(windows)]
    {
        use windows::core::Interface;
        // SAFETY: only the interface's address is read.
        if let Some(h) = unsafe { device.as_hal::<wgpu::hal::api::Dx12>() } {
            return Some(h.raw_device().as_raw() as u64);
        }
    }
    let _ = device;
    None
}

// Send and Sync stated for these types instead of worked out from their fields: proving
// them through wgpu's types (its devices reach naga's) took every program that holds an
// input or output past the compiler's recursion limit. Sound because the wgpu types they
// hold are Send and Sync, which the compiler checks here, once.
const _: () = {
    const fn shared<T: Send + Sync>() {}
    shared::<wgpu::Device>();
    shared::<wgpu::Queue>();
    shared::<wgpu::Buffer>();
    shared::<wgpu::BindGroupLayout>();
    shared::<wgpu::ComputePipeline>();
};
/// Buffers kept for pictures copied on the GPU (a sender's, for its taps there), and the
/// pass that copies them, with its device.
pub struct BufferPool(
    pub std::sync::Mutex<Buffers>,
    pub std::sync::Mutex<Option<(Option<u64>, PlaneCopy)>>,
);

impl Default for BufferPool {
    fn default() -> Self {
        BufferPool(
            std::sync::Mutex::new(Buffers::new(
                "tapped on the GPU",
                wgpu::BufferUsages::COPY_DST
                    | wgpu::BufferUsages::COPY_SRC
                    | wgpu::BufferUsages::STORAGE,
                8,
            )),
            std::sync::Mutex::new(None),
        )
    }
}

// SAFETY: fields of the types checked above, and of std's Send + Sync types.
unsafe impl Send for BufferPool {}
// SAFETY: as above.
unsafe impl Sync for BufferPool {}
// SAFETY: as above.
unsafe impl Send for ReadBuffers {}
// SAFETY: as above.
unsafe impl Sync for ReadBuffers {}
// SAFETY: as above.
unsafe impl Send for GpuHandIn {}
// SAFETY: as above.
unsafe impl Sync for GpuHandIn {}
// SAFETY: as above.
unsafe impl Send for GpuPicture {}
// SAFETY: as above.
unsafe impl Sync for GpuPicture {}
// SAFETY: as above (and the share server's handle, plain data).
unsafe impl Send for GpuRing {}
// SAFETY: as above.
unsafe impl Sync for GpuRing {}
// SAFETY: as above.
unsafe impl Send for GpuSlots {}
// SAFETY: as above.
unsafe impl Sync for GpuSlots {}

pub(super) const WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// Waits for the GPU's work up to `sub` (or all of it).
pub(super) fn wait(device: &wgpu::Device, sub: Option<wgpu::SubmissionIndex>) -> io::Result<()> {
    device
        .poll(wgpu::PollType::Wait {
            submission_index: sub,
            timeout: Some(WAIT),
        })
        .map(|_| ())
        .map_err(|e| io::Error::other(format!("GPU: {e}")))
}

/// Maps `slice` of a buffer for reading once the work up to `sub` is done, and waits for
/// its callback, not only for the GPU: another thread polling the same device can be the
/// one that runs the callback, a moment after this thread's poll returned (seen once,
/// the buffer was mapped after the caller had given up and the next submit using it
/// failed the whole device). On a timeout the map is cancelled, so the buffer is
/// never left mapped.
pub fn map_read(
    device: &wgpu::Device,
    slice: wgpu::BufferSlice<'_>,
    sub: Option<wgpu::SubmissionIndex>,
) -> io::Result<()> {
    use std::sync::atomic::{AtomicU8, Ordering};
    // 0 waiting, 1 mapped, 2 failed.
    let state = std::sync::Arc::new(AtomicU8::new(0));
    {
        let state = state.clone();
        slice.map_async(wgpu::MapMode::Read, move |r| {
            state.store(if r.is_ok() { 1 } else { 2 }, Ordering::Release)
        });
    }
    let end = std::time::Instant::now() + WAIT;
    loop {
        match state.load(Ordering::Acquire) {
            1 => return Ok(()),
            2 => return Err(io::Error::other("GPU: a buffer could not be mapped")),
            _ => {}
        }
        if std::time::Instant::now() >= end {
            slice.buffer().unmap();
            return Err(io::Error::other("GPU: a buffer wasn't mapped in time"));
        }
        let polled = device.poll(wgpu::PollType::Wait {
            submission_index: sub.clone(),
            timeout: Some(WAIT),
        });
        if polled.is_err() {
            // The callback may still be on its way from another thread's poll.
            std::thread::yield_now();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Read picture after picture through one buffer kept; another size has its own, no
    /// more than [`ReadBuffers::KEPT`] of them.
    #[test]
    fn read_back_buffers_are_kept_by_their_reader() {
        let Some(hand) = open_device("test", true) else {
            idn_common::testing::skip("gpu", "no GPU here");
            return;
        };
        if device_key(&hand.device).is_none() {
            idn_common::testing::skip("gpu-feature", "nothing kept on this kind of device");
            return;
        }
        let picture = |rows: u32| {
            let (planes, bytes) = slot_layout(&[(16, rows)]);
            let buffer = hand.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("test"),
                size: bytes,
                usage: wgpu::BufferUsages::COPY_SRC | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            hand.queue
                .write_buffer(&buffer, 0, &vec![rows as u8; bytes as usize]);
            GpuPicture {
                buffer: std::sync::Arc::new(buffer),
                planes,
            }
        };
        let kept = ReadBuffers::default();
        for _ in 0..3 {
            let p = picture(2).read_planes_kept(&hand, &kept).expect("read");
            assert_eq!(p, [vec![2u8; 32]]);
            assert_eq!(kept.0.lock_ok().len(), 1);
        }
        for rows in 3..10 {
            picture(rows).read_planes_kept(&hand, &kept).expect("read");
        }
        assert_eq!(kept.0.lock_ok().len(), ReadBuffers::KEPT);
        // Another device's are let go.
        let other = kept.0.lock_ok()[0].0.wrapping_add(1);
        let b = kept.0.lock_ok()[0].1.clone();
        kept.give(Some(other), b);
        assert_eq!(kept.0.lock_ok().len(), 1);
        // So they are by a look for one, before a picture is read.
        assert!(kept.take(device_key(&hand.device), 1).is_none());
        assert!(kept.0.lock_ok().is_empty());
        // One unused for a while is let go, one just used stays.
        for rows in 2..4 {
            picture(rows).read_planes_kept(&hand, &kept).expect("read");
        }
        kept.0.lock_ok()[0].2 -= ReadBuffers::KEPT_FOR;
        kept.let_go_unused();
        assert_eq!(kept.0.lock_ok().len(), 1);
        kept.0.lock_ok()[0].2 -= ReadBuffers::KEPT_FOR;
        assert!(kept.take(device_key(&hand.device), 1).is_none());
        assert!(kept.0.lock_ok().is_empty());
    }
}
