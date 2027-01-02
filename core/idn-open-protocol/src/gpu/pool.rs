//! What every program that works on the GPU needs alike, one copy for all of them:
//! waiting for wgpu's requests, opening a device, buffers handed out as pictures
//! and taken back, and staging buffers kept mapped for writing.

use super::GpuHandIn;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

/// How long the GPU may take before it counts as stuck.
const WAIT: Duration = Duration::from_secs(2);

/// `f` polled to its end on this thread: wgpu's requests (an adapter, a device), which
/// finish by themselves on its native backends.
pub fn block_on<F: std::future::Future>(f: F) -> F::Output {
    let mut f = std::pin::pin!(f);
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    loop {
        if let std::task::Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
        std::thread::yield_now();
    }
}

/// wgpu's instance as IDN's programs open it: [`with_idn_defaults`] on wgpu's own from the
/// environment, with no display handle.
pub fn instance_descriptor() -> wgpu::InstanceDescriptor {
    with_idn_defaults(wgpu::InstanceDescriptor::new_without_display_handle_from_env())
}

/// `desc` as IDN's programs open wgpu: on Windows, Direct3D 12 (unless `WGPU_BACKEND`
/// says: what shares pictures with the switcher, the monitor and OBS, §E.27) and its
/// shaders compiled by DXC, `dxcompiler.dll` beside the program (unless
/// `WGPU_DX12_COMPILER` says). Without it wgpu takes FXC, which couldn't compile the
/// SpeedHQ encoder ("unable to unroll loop"). Elsewhere `desc` as it is.
pub fn with_idn_defaults(desc: wgpu::InstanceDescriptor) -> wgpu::InstanceDescriptor {
    #[allow(unused_mut)]
    let mut desc = desc;
    #[cfg(windows)]
    {
        if std::env::var_os("WGPU_BACKEND").is_none() {
            desc.backends = wgpu::Backends::DX12;
        }
        if std::env::var_os("WGPU_DX12_COMPILER").is_none()
            && let Some(dll) = std::env::current_exe()
                .ok()
                .and_then(|e| e.parent().map(|d| d.join("dxcompiler.dll")))
                .filter(|p| p.is_file())
        {
            desc.backend_options.dx12.shader_compiler = wgpu::Dx12Compiler::DynamicDxc {
                dxc_path: dll.to_string_lossy().into_owned(),
            };
        }
    }
    desc
}

/// An instance from [`instance_descriptor`], on `backends` where given (OBS's interop
/// needs one: Direct3D 12 on Windows, Vulkan on Linux).
pub fn instance(backends: Option<wgpu::Backends>) -> wgpu::Instance {
    let mut d = instance_descriptor();
    if let Some(b) = backends {
        d.backends = b;
    }
    wgpu::Instance::new(d)
}

/// Whether a software GPU (wgpu's fallback adapter, llvmpipe, WARP) will do.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Software {
    /// Never: no GPU without a real one.
    #[default]
    No,
    /// The best adapter there is, whatever it is.
    Allowed,
    /// A real one first, else wgpu's software fallback (a display that must show
    /// something).
    Fallback,
}

/// What [`adapter`] looks for. The default: the high-performance GPU on an instance of
/// [`instance_descriptor`], not a software one.
#[derive(Default)]
pub struct AdapterOpts<'a> {
    /// The instance to look on (one a surface was made from); `None`: one of
    /// [`instance`]`(backends)`.
    pub instance: Option<&'a wgpu::Instance>,
    /// Backends for the instance made here (not with `instance` given).
    pub backends: Option<wgpu::Backends>,
    /// A surface the adapter must be able to draw on.
    pub surface: Option<&'a wgpu::Surface<'a>>,
    /// Whether a software GPU will do.
    pub software: Software,
}

/// This machine's high-performance GPU as `opts` asks; `Err` says why there is none.
pub fn adapter(opts: &AdapterOpts<'_>) -> Result<wgpu::Adapter, String> {
    let own;
    let inst = match opts.instance {
        Some(i) => i,
        None => {
            own = instance(opts.backends);
            &own
        }
    };
    let pick = |fallback: bool| {
        block_on(inst.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            force_fallback_adapter: fallback,
            compatible_surface: opts.surface,
            ..Default::default()
        }))
    };
    let found = match pick(false) {
        Err(_) if opts.software == Software::Fallback => pick(true),
        a => a,
    };
    let a = found.map_err(|e| format!("no GPU: {e}"))?;
    let info = a.get_info();
    if info.device_type == wgpu::DeviceType::Cpu && opts.software == Software::No {
        return Err(format!("only a software GPU ({})", info.name));
    }
    Ok(a)
}

/// An adapter's name for the log: `Radeon 680M (Vulkan)`.
pub fn adapter_name(a: &wgpu::Adapter) -> String {
    let info = a.get_info();
    format!("{} ({:?})", info.name, info.backend)
}

/// A device on `adapter` as `desc` asks, through [`super::request_device`] (shared
/// memory the GPU reads where it can, [`super::import_host`]); `Err` names the adapter
/// and why.
pub fn open_on(
    adapter: &wgpu::Adapter,
    desc: &wgpu::DeviceDescriptor<'_>,
) -> Result<GpuHandIn, String> {
    let (device, queue) = super::request_device(adapter, desc)
        .map_err(|e| format!("{}: {e}", adapter_name(adapter)))?;
    Ok(GpuHandIn { device, queue })
}

/// The first error a device reported (a lost device, out of memory), kept for its owner
/// to read: wgpu's default handler panics.
pub type ErrorSlot = Arc<std::sync::Mutex<Option<String>>>;

/// `device`'s uncaptured errors caught into a new [`ErrorSlot`] (the first kept until
/// taken). Only for a device this program opened: a host's device keeps the host's
/// handler.
pub fn catch_errors(device: &wgpu::Device) -> ErrorSlot {
    let slot = ErrorSlot::default();
    let s = slot.clone();
    device.on_uncaptured_error(Arc::new(move |e: wgpu::Error| {
        let mut kept = s.lock().unwrap_or_else(|p| p.into_inner());
        kept.get_or_insert_with(|| e.to_string());
    }));
    slot
}

/// A device on this machine's best GPU, with wgpu's default limits and features (and
/// shared memory readable by the GPU where it can: [`super::import_host`]): Direct3D
/// 12 on Windows (unless `WGPU_BACKEND` says), what shares pictures with the switcher, the
/// monitor and OBS. `None` without one, or with only a software one unless `software`.
pub fn open_device(label: &str, software: bool) -> Option<GpuHandIn> {
    let a = adapter(&AdapterOpts {
        software: if software {
            Software::Allowed
        } else {
            Software::No
        },
        ..Default::default()
    })
    .ok()?;
    open_on(
        &a,
        &wgpu::DeviceDescriptor {
            label: Some(label),
            ..Default::default()
        },
    )
    .ok()
}

/// Calls to [`Buffers::get`] a size may go unasked for before its buffers are let go.
const SIZE_KEPT_CALLS: u64 = 8;

/// Buffers handed out (as pictures, in `Arc`s) and taken back once nothing holds them: one
/// of the size asked for that is free, else a new one; `keep` of each size kept for reuse,
/// any more (a receiver holding many) made and let go. A size not asked for in 8 calls
/// lets its buffers go (a new picture size); sizes asked for in turn (one shrink for
/// receivers of two sizes) keep theirs. Asked for on another device, it lets all go.
pub struct Buffers {
    label: &'static str,
    usage: wgpu::BufferUsages,
    keep: usize,
    /// Each with the call its size was last asked for in.
    list: Vec<(Arc<wgpu::Buffer>, u64)>,
    calls: u64,
    /// The key of the device they are on ([`device_key`](super::device_key)).
    device: Option<u64>,
}

impl Buffers {
    /// None yet; each made with `label` and `usage`.
    pub const fn new(label: &'static str, usage: wgpu::BufferUsages, keep: usize) -> Buffers {
        Buffers {
            label,
            usage,
            keep,
            list: Vec::new(),
            calls: 0,
            device: None,
        }
    }

    /// A buffer of `size` bytes no one else holds.
    pub fn get(&mut self, device: &wgpu::Device, size: u64) -> Arc<wgpu::Buffer> {
        let on = super::device_key(device);
        if self.device != on {
            self.list.clear();
            self.device = on;
        }
        self.calls += 1;
        let now = self.calls;
        for (b, asked) in &mut self.list {
            if b.size() == size {
                *asked = now;
            }
        }
        self.list
            .retain(|(_, asked)| now - *asked < SIZE_KEPT_CALLS);
        if let Some((b, _)) = self
            .list
            .iter()
            .find(|(b, _)| b.size() == size && Arc::strong_count(b) == 1)
        {
            return b.clone();
        }
        let b = Arc::new(device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(self.label),
            size,
            usage: self.usage,
            mapped_at_creation: false,
        }));
        if self.list.iter().filter(|(b, _)| b.size() == size).count() < self.keep {
            self.list.push((b.clone(), now));
        }
        b
    }

    /// Lets go of those it keeps; the ones handed out stay with who has them.
    pub fn let_go(&mut self) {
        self.list.clear();
    }
}

/// Staging buffers kept mapped for writing (`MAP_WRITE`), each mapped again once its copy
/// is done, up to three in flight: what goes up is written in place. Through the queue's
/// own staging each upload was a new allocation, its pages faulted in (2,500 a second for
/// a 1080×1920 picture).
pub struct Staging {
    label: &'static str,
    list: Vec<(wgpu::Buffer, Arc<AtomicU8>)>,
}

/// A [`Staging`] buffer is mapped: free to be written.
const MAPPED: u8 = 0;
/// Its copy is under way: mapped again after it.
const IN_FLIGHT: u8 = 1;
/// Mapping it again failed: it never comes back by itself.
const BROKEN: u8 = 2;

/// Whether a [`Staging`] buffer in `state` stays in the list, `large` enough for the next
/// upload or not: one in flight always, a broken one never. A broken one kept its place, and
/// with three of them every later upload failed.
fn kept(state: &AtomicU8, large: bool) -> bool {
    match state.load(Ordering::Acquire) {
        IN_FLIGHT => true,
        MAPPED => large,
        _ => false,
    }
}

impl Staging {
    /// None yet; each made with `label`.
    pub const fn new(label: &'static str) -> Staging {
        Staging {
            label,
            list: Vec::new(),
        }
    }

    /// `size` bytes (a multiple of 4) written by `fill` into a staging buffer (it says whether it wrote
    /// them), then `encode` given an encoder and that buffer to record its copies (and any
    /// work after them), submitted: what is submitted later on the queue runs after it.
    /// `Ok(false)`: `fill` couldn't, nothing submitted.
    pub fn upload(
        &mut self,
        hand: &GpuHandIn,
        size: u64,
        fill: impl FnOnce(&mut wgpu::WriteOnly<'_, [u8]>) -> bool,
        encode: impl FnOnce(&mut wgpu::CommandEncoder, &wgpu::Buffer),
    ) -> io::Result<bool> {
        let d = &hand.device;
        // Buffers too small for this size are let go once free (sizes vary: a frame's
        // coefficients; a new buffer each frame was a zeroed allocation each frame).
        // (The mappings' callbacks run as the device is polled.)
        let _ = d.poll(wgpu::PollType::Poll);
        self.list.retain(|(b, state)| kept(state, b.size() >= size));
        let free = |list: &[(wgpu::Buffer, Arc<AtomicU8>)]| {
            list.iter()
                .position(|s| s.0.size() >= size && s.1.load(Ordering::Acquire) == MAPPED)
        };
        let mut k = free(&self.list);
        if k.is_none() && self.list.len() >= 3 {
            // All three in flight: the oldest's mapping waited for, then those too small
            // let go (three too small in flight failed a larger upload).
            d.poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: Some(WAIT),
            })
            .map_err(|e| io::Error::other(format!("GPU: {e}")))?;
            self.list.retain(|(b, state)| kept(state, b.size() >= size));
            k = free(&self.list);
        }
        let k = match k {
            Some(k) => k,
            None if self.list.len() < 3 => {
                self.list.push((
                    d.create_buffer(&wgpu::BufferDescriptor {
                        label: Some(self.label),
                        // With room to grow: the next somewhat larger fits too.
                        size: (size + size / 4).next_multiple_of(wgpu::COPY_BUFFER_ALIGNMENT),
                        usage: wgpu::BufferUsages::MAP_WRITE | wgpu::BufferUsages::COPY_SRC,
                        mapped_at_creation: true,
                    }),
                    Arc::new(AtomicU8::new(MAPPED)),
                ));
                self.list.len() - 1
            }
            None => return Err(io::Error::other("GPU: no staging buffer came back")),
        };
        let (up, state) = &self.list[k];
        {
            let mut view = up.slice(..size).get_mapped_range_mut().map_err(|e| {
                state.store(BROKEN, Ordering::Release);
                io::Error::other(format!("GPU: {e}"))
            })?;
            if !fill(&mut view.slice(..)) {
                return Ok(false);
            }
        }
        up.unmap();
        state.store(IN_FLIGHT, Ordering::Release);
        let mut enc = d.create_command_encoder(&Default::default());
        encode(&mut enc, up);
        hand.queue.submit([enc.finish()]);
        let again = state.clone();
        up.slice(..).map_async(wgpu::MapMode::Write, move |r| {
            let state = if r.is_ok() { MAPPED } else { BROKEN };
            again.store(state, Ordering::Release);
        });
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A staging buffer whose mapping failed goes, whatever its size; one in flight stays.
    #[test]
    fn a_staging_buffer_that_failed_to_map_is_let_go() {
        let kept = |state, large| kept(&AtomicU8::new(state), large);
        assert!(kept(MAPPED, true) && !kept(MAPPED, false));
        assert!(kept(IN_FLIGHT, true) && kept(IN_FLIGHT, false));
        assert!(!kept(BROKEN, true) && !kept(BROKEN, false));
        let Some(hand) = open_device("test", true) else {
            idn_common::testing::skip("gpu", "no GPU here");
            return;
        };
        let mut s = Staging::new("test");
        for _ in 0..3 {
            // Every buffer there is failed: a new one is made.
            for (_, state) in &s.list {
                state.store(BROKEN, Ordering::Release);
            }
            assert!(s.upload(&hand, 256, |_| true, |_, _| {}).unwrap());
            assert_eq!(s.list.len(), 1);
            // (Its own mapping's answer in before the next round marks it.)
            hand.device
                .poll(wgpu::PollType::Wait {
                    submission_index: None,
                    timeout: Some(WAIT),
                })
                .unwrap();
        }
    }

    #[test]
    fn buffers_of_two_sizes_asked_in_turn_are_kept() {
        let Some(hand) = open_device("test", true) else {
            idn_common::testing::skip("gpu", "no GPU here");
            return;
        };
        let mut p = Buffers::new("test", wgpu::BufferUsages::COPY_SRC, 2);
        for _ in 0..4 {
            assert_eq!(p.get(&hand.device, 256).size(), 256);
            assert_eq!(p.get(&hand.device, 512).size(), 512);
        }
        assert_eq!(p.list.len(), 2, "one of each size, reused");
        // A size no longer asked for is let go after a while.
        for _ in 0..SIZE_KEPT_CALLS {
            p.get(&hand.device, 512);
        }
        assert!(p.list.iter().all(|(b, _)| b.size() == 512));
    }

    /// A buffer of one device is never handed out for another.
    #[test]
    fn buffers_of_another_device_are_let_go() {
        let open = || open_device("test", true);
        let (Some(one), Some(two)) = (open(), open()) else {
            idn_common::testing::skip("gpu", "no GPU here");
            return;
        };
        if super::super::device_key(&one.device).is_none() {
            idn_common::testing::skip("gpu", "its devices can't be told apart");
            return;
        }
        let mut p = Buffers::new("test", wgpu::BufferUsages::COPY_SRC, 2);
        let first = Arc::downgrade(&p.get(&one.device, 256));
        assert!(first.upgrade().is_some(), "kept");
        p.get(&two.device, 256);
        assert!(first.upgrade().is_none());
        assert_eq!(p.list.len(), 1);
        p.let_go();
        assert!(p.list.is_empty());
    }
}
