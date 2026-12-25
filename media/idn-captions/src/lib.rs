//! Live captions on this machine (G2, spec/extensions/idn-captions.md): speech from an
//! IDN sound source turned into text by whisper.cpp (MIT, through whisper-rs), sent as
//! caption lines on a text-only IDN source (`text/1`, idn-extensions.md §E.22.3) — a
//! draft at about every second, corrected in place, final at a pause. Nothing leaves the
//! machine but the text.
//!
//! # Priority: whisper in a worker process
//!
//! Caption passes must never take CPU from a program's frames. whisper.cpp starts its own
//! threads on every pass; on Windows a new thread doesn't inherit its creator's thread
//! priority and ggml leaves them at NORMAL, so lowering the calling thread covered only its
//! own share. By default ([`EngineConfig::priority`] = [`Priority::Low`]) whisper runs in a worker
//! process of its own below normal priority (Windows: the below-normal priority class;
//! Unix: nice 10); [`Priority::Lowest`] puts it at the lowest (the idle class; nice 19),
//! [`Priority::Normal`] in this process as before. Only whisper's work moves there (the
//! model, its device, the passes); everything else of the [`Engine`] stays here.
//! [`Engine::in_worker`], [`Engine::priority`] and [`Engine::device`] say where and how
//! it runs. The pipe protocol is in [`worker`]'s documentation.
//!
//! The worker is a program run as `PROGRAM --idn-captions-worker low|lowest` that calls
//! [`worker::serve_if_asked`] first thing in its `main`; `idn` does. Found as
//! [`EngineConfig::worker`], else the switch `IDN_CAPTIONS_WORKER` (a path; `off`: none),
//! else the program that carries IDN's helpers when one is set
//! (`idn_common::paths::set_helper_program`), then `idn` (`idn.exe`) in IDN's programs folder (next to this program), else `idn` on
//! `PATH`. An embedder can be its own worker instead:
//!
//! ```no_run
//! // First thing in `main`: before any thread starts.
//! idn_captions::worker::serve_if_asked();
//! // … the program as usual; for its captions:
//! let _cfg = idn_captions::EngineConfig {
//!     worker: std::env::current_exe().ok(),
//!     ..Default::default()
//! };
//! ```
//!
//! whisper runs in this process only when no worker program is found, or none found starts
//! and says IDN's hello within [`worker::HELLO_WITHIN`] (so GNU libidn's `idn` on `PATH`
//! is passed over); the log says so once a process, with why ("captions: whisper runs in
//! this process at normal priority: …"). A worker that is slow, starved or ended never
//! brings whisper back here:
//!
//! - a pass not answered within [`EngineConfig::worker_timeout`] is skipped (that step's
//!   error "captions: a pass took over N s; skipped") and the worker kept;
//! - a worker that ends (while loading the model or later) is started again after 1 s,
//!   5 s, 30 s, then every 60 s (afresh once one has run 10 minutes), on the CPU after one
//!   that ended loading the model on the GPU; meanwhile each step is an error saying so,
//!   and each change is logged once;
//! - a model the worker can't load is [`Engine::new`]'s error.
//!
//! Dropping the engine waits for nothing: the worker's input is closed (it ends of
//! itself) and a thread of its own kills it a second later if not.
//!
//! **"auto" measures in the worker**, at its priority, under whatever else the machine is
//! doing at the time ([`auto_choose`]): a busy box picks a smaller model. The choice is kept
//! in `auto.txt` (English) or `auto-multilingual.txt` in the models folder, with the
//! device's name (asked of the worker): one device each, so another device measures again
//! and replaces the choice kept, as deleting the file does.
//!
//! # Device: never a built-in GPU by default
//!
//! [`EngineConfig::gpu`] allows a GPU at all (off: the CPU); [`EngineConfig::gpu_device`]
//! says which ([`GpuDevice`]). By default ([`GpuDevice::Auto`]) whisper runs on a card of
//! its own (the one with the most memory first) if the machine has one, else on the CPU:
//! never on a GPU built into the processor, which also renders the screens (whisper's
//! passes there made frames late: about 370 a minute, against about 1 a minute with
//! whisper on the CPU at [`Priority::Lowest`]). [`GpuDevice::Integrated`] (`any`) allows
//! any GPU, a built-in one too; a card of its own still comes first.
//! [`GpuDevice::Index`] and [`GpuDevice::Name`] name one ([`gpus_here`] lists them, as
//! `idn captions --list-gpus` does; an index is ggml's numbering, not the list's order),
//! and one not on the machine is logged (once a process) and `Auto`'s choice taken. The
//! worker chooses with the same function as whisper in this process. The
//! device's name ([`Engine::device`]) and the key of "auto"'s kept choice follow the
//! device chosen: on a machine with a built-in GPU alone, "auto" now measures the CPU.
//!
//! **On Linux, nice ranks threads only within their cgroup.** Under systemd an embedding
//! application's unit (or session scope) and the IDN Node's unit (which runs `idn
//! captions`) compete by their `CPUWeight`, whatever the worker's nice value: a worker
//! started by the application itself ranks below the application's frames, one started
//! by the Node only below the Node's own work.
//!
//! # Transcripts on request
//!
//! [`transcribe`]: a recording's speech written out with its times, made only when asked,
//! one job at a time by default, in the same worker process (at the lowest priority by
//! default). One [`Transcriber`] serves every caller of a process (Voice's recordings, the
//! library's files, the desk's recordings); each hands it its sound as a
//! [`transcribe::Pcm`] and keeps the result it is given. IDN Voice and the media library
//! take it as it is (it is an [`idn_voice_audio::transcribe::Transcriber`]); a host that
//! serves both gives each a clone:
//!
//! ```no_run
//! # fn wire(
//! #     lib: &idn_library::server::LibraryServer,
//! #     models: std::path::PathBuf,
//! # ) -> Result<(), String> {
//! let t = idn_captions::Transcriber::start(idn_captions::TranscribeConfig::new(models))?;
//! lib.set_transcriber(Some(std::sync::Arc::new(t.clone())));
//! // voice.set_transcriber(Some(std::sync::Arc::new(t)));
//! # Ok(())
//! # }
//! ```

mod engine;
mod filter;
mod gpu;
mod models;
pub mod program;
mod sound;
pub mod transcribe;
mod whisper;
pub mod worker;

pub use engine::*;
pub use filter::*;
pub use gpu::*;
pub use models::*;
pub use transcribe::{TranscribeConfig, Transcriber};

/// whisper.cpp's sample rate.
pub const RATE: u32 = 16_000;

/// 48 kHz (or any rate) mono to 16 kHz: a box filter of each output sample's span
/// (enough for speech recognition).
pub fn to_16k(samples: &[f32], rate: u32) -> Vec<f32> {
    idn_open_protocol::audio::resample::simple(samples, rate, RATE)
}
