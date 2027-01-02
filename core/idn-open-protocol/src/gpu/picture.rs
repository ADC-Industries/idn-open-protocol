//! A picture on the GPU (a buffer and its planes): copying a plane into a texture, reading it back; the devices' keys and the buffers pictures are made in.

use super::*;
use crate::mem::copy_uncached;
use idn_common::sync::LockOk as _;

/// A picture handed over on the GPU: its planes in `buffer` (a copy of the sender's slot,
/// the receiver's own), laid out as [`slot_layout`] lays them.
#[derive(Clone, Debug)]
pub struct GpuPicture {
    /// The planes' buffer (`COPY_SRC`, `STORAGE`), the receiver's own.
    pub buffer: std::sync::Arc<wgpu::Buffer>,
    /// Where each plane is in it: Y, Cb, Cr (and alpha). (A tone-mapped picture is one plane
    /// of RGBA, four samples a pixel.)
    pub planes: Vec<PlaneAt>,
    /// Its layout, size, depth and colours.
    pub desc: PictureDesc,
}

impl GpuPicture {
    /// The picture `desc` says, whose planes lie in `buffer` as `planes` says.
    pub fn new(
        buffer: std::sync::Arc<wgpu::Buffer>,
        planes: Vec<PlaneAt>,
        desc: PictureDesc,
    ) -> Self {
        GpuPicture {
            buffer,
            planes,
            desc,
        }
    }

    /// An 8-bit picture in BT.709, limited range, its layout read off its planes' sizes.
    pub fn eight(buffer: std::sync::Arc<wgpu::Buffer>, planes: Vec<PlaneAt>) -> Self {
        let sizes: Vec<_> = planes.iter().map(|p| (p.width, p.height)).collect();
        GpuPicture::new(buffer, planes, PictureDesc::of_planes(&sizes))
    }

    /// The same picture in these colours.
    pub fn with_color(mut self, color: crate::color::ColorConfig) -> Self {
        self.desc.color = color;
        self
    }

    /// `Unsupported` for a picture of 16-bit samples: for a stage that reads bytes. Its
    /// caller then goes on as where that stage isn't there.
    pub fn needs_eight(&self, stage: &str) -> io::Result<()> {
        match self.desc.depth {
            Depth::Eight => Ok(()),
            Depth::Sixteen => Err(unsupported(&format!(
                "{stage}: takes 8-bit pictures, not one of 16 bits a sample"
            ))),
        }
    }

    /// Copies plane `k` into `texture` (of its size, `COPY_DST`): an R8 texture for an 8-bit
    /// picture, an R16 one (`R16Uint`, or `R16Unorm` where the device has it) for one of 16
    /// bits. See [`desc`](Self::desc)`.depth` first where pictures above 8 bits were asked
    /// for: 16-bit samples aren't copied into a texture of one byte a pixel (it stays as it
    /// was).
    pub fn copy_plane(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        k: usize,
        texture: &wgpu::Texture,
    ) {
        // (wgpu would refuse the copy, and with it everything in the same submission.)
        if self.desc.depth == Depth::Sixteen && texture.format().block_copy_size(None) == Some(1) {
            return;
        }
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

    /// The planes read back into CPU memory (packed rows) in 8 bits, for what needs them
    /// there (a recording): a copy to a mapped buffer, waited for. 16-bit samples come
    /// rounded to 8. For one picture; who reads one after another:
    /// [`read_planes_kept`](Self::read_planes_kept).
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
        let sixteen = self.desc.depth == Depth::Sixteen;
        let mut line = Vec::new();
        self.read_rows(hand, kept, crate::shq::Plane::buffer, |row, out| {
            if sixteen {
                // (Rounded as `Plane16::to_8bit` does.)
                for (out, v) in out.iter_mut().zip(words(out_of(row, &mut line))) {
                    *out = ((u32::from(v) + 128) >> 8).min(255) as u8;
                }
            } else {
                copy_uncached(out, row);
            }
        })
    }

    /// As [`read_planes_kept`](Self::read_planes_kept), in 16 bits a sample: an 8-bit
    /// picture's `v` as `v << 8`.
    pub fn read_planes16_kept(
        &self,
        hand: &GpuHandIn,
        kept: &ReadBuffers,
    ) -> io::Result<Vec<Vec<u16>>> {
        let sixteen = self.desc.depth == Depth::Sixteen;
        let mut line = Vec::new();
        self.read_rows(hand, kept, crate::shq::Plane16::buffer, |row, out| {
            let row = out_of(row, &mut line);
            if sixteen {
                out.iter_mut().zip(words(row)).for_each(|(out, v)| *out = v);
            } else {
                (out.iter_mut().zip(row)).for_each(|(out, v)| *out = u16::from(*v) << 8);
            }
        })
    }

    /// Reads the planes back, each into a buffer of `buffer`'s (of so many samples, whatever
    /// they are): each row's bytes, without what pads them, given to `put` with that row of it,
    /// which writes all of it. (The bytes are in memory mapped from the GPU, which the CPU may
    /// not cache: read once, in order.)
    fn read_rows<T>(
        &self,
        hand: &GpuHandIn,
        kept: &ReadBuffers,
        buffer: impl Fn(usize) -> Vec<T>,
        mut put: impl FnMut(&[u8], &mut [T]),
    ) -> io::Result<Vec<Vec<T>>> {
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
        if kept.looks {
            // (Not done by then: what follows says so.)
            let from = std::time::Instant::now();
            let done = || submission_done(&hand.device, &sub);
            look_until(
                WAIT,
                LOOK_EVERY,
                || from.elapsed(),
                std::thread::sleep,
                done,
            );
        }
        map_read(&hand.device, down.slice(..used), sub).map_err(|e| {
            io::Error::other(format!("gpu/1: the picture could not be read back ({e})"))
        })?;
        let data = down
            .slice(..used)
            .get_mapped_range()
            .map_err(|e| io::Error::other(format!("gpu/1 read back: {e}")))?;
        let sample = self.desc.depth.bytes() as usize;
        let planes = self
            .planes
            .iter()
            .map(|p| {
                let (w, r) = (p.width as usize, p.row_bytes as usize);
                let mut out = buffer(w * p.height as usize);
                for (y, out) in out.chunks_exact_mut(w.max(1)).enumerate() {
                    let at = p.offset as usize + y * r;
                    put(&data[at..at + w * sample], out);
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

/// `row`, in memory mapped from the GPU, copied out of it into `line`: for what reads it a sample
/// at a time.
fn out_of<'a>(row: &[u8], line: &'a mut Vec<u8>) -> &'a [u8] {
    line.resize(row.len(), 0);
    copy_uncached(line, row);
    line
}

/// A row's 16-bit samples.
fn words(row: &[u8]) -> impl Iterator<Item = u16> + '_ {
    row.as_chunks::<2>()
        .0
        .iter()
        .map(|b| u16::from_le_bytes(*b))
}

/// Read-back buffers for [`GpuPicture::read_planes_kept`], held by whoever reads picture
/// after picture and gone with it, or once unused for a few seconds: looked at whenever one
/// is taken, and by [`let_go_unused`](Self::let_go_unused). (They were the process's: up to
/// four large buffers, and through them the GPU device, stayed after the device was closed
/// or lost.)
#[derive(Default)]
pub struct ReadBuffers {
    kept: std::sync::Mutex<Vec<KeptBuffer>>,
    /// The GPU is looked at until it is done, not waited for in the driver.
    looks: bool,
}

/// A buffer kept: its device's key, and when it was last used.
type KeptBuffer = (u64, wgpu::Buffer, std::time::Instant);

impl ReadBuffers {
    /// Most kept: a source's whole picture and its smaller copies, and one more reader.
    const KEPT: usize = 4;
    /// One unused for this long is let go.
    const KEPT_FOR: std::time::Duration = std::time::Duration::from_secs(5);

    /// For a reader whose pictures have time while others hand work to the same device: it looks
    /// every [`LOOK_EVERY`] whether the GPU is done with a picture. (A wait in the driver can hold
    /// up what they hand over meanwhile.)
    pub fn looking() -> ReadBuffers {
        ReadBuffers {
            looks: true,
            ..ReadBuffers::default()
        }
    }

    /// Lets go of the buffers unused for a few seconds: for an owner that may read no more
    /// pictures for a while, from something it does regularly anyway.
    pub fn let_go_unused(&self) {
        self.kept
            .lock_ok()
            .retain(|(_, _, used)| used.elapsed() < Self::KEPT_FOR);
    }

    /// One of `size` bytes on the device with `key`, if there is; those of another device
    /// and those unused for a while let go.
    fn take(&self, key: Option<u64>, size: u64) -> Option<wgpu::Buffer> {
        let mut kept = self.kept.lock_ok();
        kept.retain(|(d, _, used)| Some(*d) == key && used.elapsed() < Self::KEPT_FOR);
        let k = kept.iter().position(|(_, b, _)| b.size() == size)?;
        Some(kept.swap_remove(k).1)
    }

    /// `buffer` kept for the next picture; those of another device let go.
    fn give(&self, key: Option<u64>, buffer: wgpu::Buffer) {
        let Some(key) = key else { return };
        let mut kept = self.kept.lock_ok();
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
    use crate::shq::Fourcc;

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
            let (planes, bytes) = slot_layout(&[(16, rows)], Depth::Eight);
            let buffer = hand.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("test"),
                size: bytes,
                usage: wgpu::BufferUsages::COPY_SRC | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            hand.queue
                .write_buffer(&buffer, 0, &vec![rows as u8; bytes as usize]);
            GpuPicture::eight(std::sync::Arc::new(buffer), planes)
        };
        // (By one that looks until the GPU is done, the same samples.)
        let looking = ReadBuffers::looking();
        let p = picture(2).read_planes_kept(&hand, &looking).expect("read");
        assert_eq!(p, [vec![2u8; 32]]);
        let p = picture(2)
            .read_planes16_kept(&hand, &looking)
            .expect("read");
        assert_eq!(p, [vec![0x200u16; 32]]);
        let kept = ReadBuffers::default();
        for _ in 0..3 {
            let p = picture(2).read_planes_kept(&hand, &kept).expect("read");
            assert_eq!(p, [vec![2u8; 32]]);
            assert_eq!(kept.kept.lock_ok().len(), 1);
        }
        for rows in 3..10 {
            picture(rows).read_planes_kept(&hand, &kept).expect("read");
        }
        assert_eq!(kept.kept.lock_ok().len(), ReadBuffers::KEPT);
        // Another device's are let go.
        let other = kept.kept.lock_ok()[0].0.wrapping_add(1);
        let b = kept.kept.lock_ok()[0].1.clone();
        kept.give(Some(other), b);
        assert_eq!(kept.kept.lock_ok().len(), 1);
        // So they are by a look for one, before a picture is read.
        assert!(kept.take(device_key(&hand.device), 1).is_none());
        assert!(kept.kept.lock_ok().is_empty());
        // One unused for a while is let go, one just used stays.
        for rows in 2..4 {
            picture(rows).read_planes_kept(&hand, &kept).expect("read");
        }
        kept.kept.lock_ok()[0].2 -= ReadBuffers::KEPT_FOR;
        kept.let_go_unused();
        assert_eq!(kept.kept.lock_ok().len(), 1);
        kept.kept.lock_ok()[0].2 -= ReadBuffers::KEPT_FOR;
        assert!(kept.take(device_key(&hand.device), 1).is_none());
        assert!(kept.kept.lock_ok().is_empty());
    }

    /// A 16-bit picture read back at both depths, and an 8-bit one: the same samples, less
    /// the bits a byte hasn't.
    #[test]
    fn a_picture_is_read_back_at_either_depth() {
        let Some(hand) = open_device("test", true) else {
            idn_common::testing::skip("gpu", "no GPU here");
            return;
        };
        let samples: Vec<u16> = (0..10u16).map(|v| 0x1000 + v * 0x0123).collect();
        let sizes = PictureDesc::eight(Fourcc::Shq4, 5, 2).plane_sizes();
        let made = |depth: Depth| {
            let (planes, bytes) = slot_layout(&sizes, depth);
            let mut data = vec![0u8; bytes as usize];
            for p in &planes {
                for (i, &v) in samples.iter().enumerate() {
                    let (x, y) = (i % 5, i / 5);
                    let at = p.offset as usize + y * p.row_bytes as usize;
                    match depth {
                        Depth::Eight => data[at + x] = (v >> 8) as u8,
                        Depth::Sixteen => {
                            data[at + 2 * x..at + 2 * x + 2].copy_from_slice(&v.to_le_bytes())
                        }
                    }
                }
            }
            let buffer = hand.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("test"),
                size: bytes,
                usage: wgpu::BufferUsages::COPY_SRC | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            hand.queue.write_buffer(&buffer, 0, &data);
            let mut p = GpuPicture::eight(std::sync::Arc::new(buffer), planes);
            assert_eq!(p.desc, PictureDesc::eight(Fourcc::Shq4, 5, 2));
            p.desc.depth = depth;
            p
        };
        let kept = ReadBuffers::default();
        let p = made(Depth::Sixteen);
        assert_eq!(
            p.needs_eight("test").unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
        let rounded: Vec<u8> = samples.iter().map(|&v| ((v + 128) >> 8) as u8).collect();
        assert_eq!(
            p.read_planes16_kept(&hand, &kept).expect("read")[2],
            samples
        );
        assert_eq!(p.read_planes_kept(&hand, &kept).expect("read")[2], rounded);
        let p = made(Depth::Eight);
        p.needs_eight("test").expect("8 bits");
        let cut: Vec<u16> = samples.iter().map(|&v| v & 0xff00).collect();
        assert_eq!(p.read_planes16_kept(&hand, &kept).expect("read")[1], cut);
    }
}
