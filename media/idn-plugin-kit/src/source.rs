//! The source side: a network source (IDN or NDI-Compatible) received on threads of its
//! own, its pictures handed to the host's [`SourceSink`] and its sound to the
//! [`SoundSink`], and the host's tally sent back to the sender.

use crate::frame::{AudioFrame, FrameFormat, ToneMap, VideoFrame};
use crate::settings::SourceSettings;
use idn_common::sync::LockOk as _;
use idn_open_protocol::gpu::{GpuHandIn, GpuPicture};
use idn_open_protocol::shq::Picture;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

mod pictures;
mod receiving;

/// Where a source's pictures go: the host's layer. Called on the source's picture thread;
/// each call copies what it needs before returning.
pub trait SourceSink: Send + 'static {
    /// A picture as samples: its planes, or RGBA when tone-mapped here. The timestamp is
    /// IDN's, in nanoseconds.
    fn video(&mut self, frame: &VideoFrame<'_>);

    /// Where the source's sound goes. Asked once, when the source starts; called on
    /// another thread than the pictures, at the same time as them.
    fn sound(&self) -> Box<dyn SoundSink>;

    /// For a host that draws pictures from GPU textures: the device they go to (a source
    /// on this machine's GPU hands its pictures over there, §E.27). Asked once, when the
    /// source starts; with `Some`, pictures go to [`SourceSink::video_gpu`] instead of
    /// [`SourceSink::video`], and HDR pictures are never tone-mapped on the CPU.
    fn gpu(&self) -> Option<GpuHandIn> {
        None
    }

    /// A picture into the host's textures: its samples `pic`, or its copy on the GPU
    /// (`on_gpu`), in `format` (its own colour space), an HDR picture with `tone`'s tone
    /// map. An error is said in the log once (until it changes).
    fn video_gpu(
        &mut self,
        pic: &Picture,
        on_gpu: Option<&GpuPicture>,
        format: FrameFormat,
        tone: Option<ToneMap>,
    ) -> Result<(), String> {
        let _ = (pic, on_gpu, format, tone);
        Err("this host draws no GPU textures".into())
    }
}

/// Where a source's sound goes ([`SourceSink::sound`]). Called on the thread that receives,
/// so the work on a picture never holds it up; each call copies what it needs before
/// returning, and is quick.
pub trait SoundSink: Send + 'static {
    /// A block of sound (at least one channel, the first not empty).
    fn audio(&mut self, audio: &AudioFrame<'_>);
}

/// A source's tally: on air (in the host's program) and cued (in its preview).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Tally {
    pub program: bool,
    pub preview: bool,
}

/// Shared with the source's threads: stop, the picture size for the host, and the tally
/// the host reports.
struct Shared {
    stop: AtomicBool,
    /// What the picture thread is doing ([`STEPS`]), for the log when stopping it takes
    /// long (a host's exit waited for ever on some source).
    step: AtomicU8,
    /// The receiving thread is handing the host sound, for the same line.
    in_sound: AtomicBool,
    width: AtomicU32,
    height: AtomicU32,
    program: AtomicBool,
    preview: AtomicBool,
    tally_changed: AtomicBool,
}

/// The picture thread's steps, as `Shared::step` holds them.
const STEPS: [&str; 6] = [
    "starting",
    "connecting to the IDN Node",
    "opening the input",
    "waiting for media",
    "handing the host a picture",
    "closing the input",
];

impl Shared {
    fn step(&self, i: usize) {
        self.step.store(i as u8, Ordering::Relaxed);
    }

    fn new(program: bool, preview: bool) -> Arc<Self> {
        Arc::new(Shared {
            stop: AtomicBool::new(false),
            step: AtomicU8::new(0),
            in_sound: AtomicBool::new(false),
            width: AtomicU32::new(0),
            height: AtomicU32::new(0),
            program: AtomicBool::new(program),
            preview: AtomicBool::new(preview),
            tally_changed: AtomicBool::new(true),
        })
    }

    fn set_tally(&self, program: bool, preview: bool) {
        // Both swapped whatever the first says (`||` skipped the preview's).
        let a = self.program.swap(program, Ordering::Relaxed) != program;
        let b = self.preview.swap(preview, Ordering::Relaxed) != preview;
        if a || b {
            self.tally_changed.store(true, Ordering::Relaxed);
        }
    }
}

/// The tally of one running source, for the host's tally list: set from any thread, sent
/// to the sender by the receiving thread.
#[derive(Clone)]
pub struct TallyHandle(Arc<Shared>);

impl TallyHandle {
    pub fn set(&self, t: Tally) {
        self.0.set_tally(t.program, t.preview);
    }

    pub fn get(&self) -> Tally {
        Tally {
            program: self.0.program.load(Ordering::Relaxed),
            preview: self.0.preview.load(Ordering::Relaxed),
        }
    }
}

/// One source. Its methods take `&self`: a host may update it on one thread while it
/// asks the size on another, so the receiving thread's state is swapped under a lock.
/// Dropping it stops the thread.
pub struct SourceSide {
    shared: Mutex<Arc<Shared>>,
    thread: Mutex<Option<JoinHandle<()>>>,
    /// The settings the receiving thread runs with: a host may hand the same settings
    /// more than once for one change (an address typed in: two receiving threads started
    /// 0.3 s apart), and the same settings again don't restart it.
    running: Mutex<Option<SourceSettings>>,
}

impl Default for SourceSide {
    fn default() -> Self {
        Self::new()
    }
}

impl SourceSide {
    pub fn new() -> Self {
        SourceSide {
            shared: Mutex::new(Shared::new(false, false)),
            thread: Mutex::new(None),
            running: Mutex::new(None),
        }
    }

    fn shared(&self) -> MutexGuard<'_, Arc<Shared>> {
        self.shared.lock_ok()
    }

    /// Whether `cfg` needs the receiving thread started (again): `false` while a live
    /// thread already runs with the same settings. Records `cfg` as the running settings
    /// when it says `true`; then [`Self::stop`] and, for a source picked, [`Self::start`].
    pub fn needs_restart(&self, cfg: &SourceSettings) -> bool {
        let mut running = self.running.lock_ok();
        let alive = self
            .thread
            .lock_ok()
            .as_ref()
            .is_some_and(|t| !t.is_finished());
        if alive && running.as_ref() == Some(cfg) {
            return false;
        }
        *running = Some(cfg.clone());
        true
    }

    /// Starts receiving with `cfg` into `sink`, the tally kept from before; one that
    /// receives already is stopped first, and waited for ([`Self::stop`]). Returns the
    /// new thread's tally, for the host's tally list.
    pub fn start(&self, cfg: SourceSettings, sink: Box<dyn SourceSink>) -> TallyHandle {
        // (Left running, the one before went on giving its pictures until the program's
        // end: nothing could stop it any more.)
        self.stop();
        let shared = {
            let mut cur = self.shared();
            *cur = Shared::new(
                cur.program.load(Ordering::Relaxed),
                cur.preview.load(Ordering::Relaxed),
            );
            cur.clone()
        };
        let thread_shared = shared.clone();
        *self.thread.lock_ok() = std::thread::Builder::new()
            .name("idn-kit-source".into())
            .spawn(move || receiving::receive(cfg, thread_shared, sink))
            .inspect_err(|e| crate::warn(&format!("source: its receiving thread: {e}")))
            .ok();
        TallyHandle(shared)
    }

    /// Stops the source's threads and waits for them (said in the log when it takes long,
    /// with where they are).
    pub fn stop(&self) {
        self.shared().stop.store(true, Ordering::Relaxed);
        let t = self.thread.lock_ok().take();
        if let Some(t) = t {
            let shared = self.shared().clone();
            let t0 = std::time::Instant::now();
            let mut next = Duration::from_secs(2);
            while !t.is_finished() {
                if t0.elapsed() >= next {
                    crate::warn(&format!(
                        "source: its threads are still busy after {} s: {}{}",
                        t0.elapsed().as_secs(),
                        STEPS[(shared.step.load(Ordering::Relaxed) as usize).min(STEPS.len() - 1)],
                        if shared.in_sound.load(Ordering::Relaxed) {
                            ", handing the host sound"
                        } else {
                            ""
                        }
                    ));
                    next += Duration::from_secs(5);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let _ = t.join();
        }
    }

    /// The current thread's tally.
    pub fn tally(&self) -> TallyHandle {
        TallyHandle(self.shared().clone())
    }

    /// The last picture's size (0×0 before the first).
    pub fn size(&self) -> (u32, u32) {
        let s = self.shared();
        (
            s.width.load(Ordering::Relaxed),
            s.height.load(Ordering::Relaxed),
        )
    }
}

impl Drop for SourceSide {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tally set through a handle reaches the thread's shared state, and a new thread
    /// keeps the tally from before.
    #[test]
    fn tally_survives_a_restart() {
        let side = SourceSide::new();
        let t = side.tally();
        side.shared().tally_changed.store(false, Ordering::Relaxed);
        t.set(Tally {
            program: true,
            preview: false,
        });
        assert!(side.shared().tally_changed.load(Ordering::Relaxed));
        let kept = {
            let mut cur = side.shared();
            *cur = Shared::new(
                cur.program.load(Ordering::Relaxed),
                cur.preview.load(Ordering::Relaxed),
            );
            TallyHandle(cur.clone())
        };
        assert_eq!(
            kept.get(),
            Tally {
                program: true,
                preview: false
            }
        );
        assert_eq!(side.size(), (0, 0));
    }
}
