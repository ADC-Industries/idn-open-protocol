//! whisper in a worker process at low priority ([`crate::Priority`]; an integrator's bug
//! run): caption passes must never take CPU from the frames of the program that runs
//! them. whisper.cpp starts its own compute threads on every pass; on Windows a new thread
//! doesn't inherit its creator's thread priority, and ggml leaves its threads at NORMAL,
//! so a lowered calling thread covered only its own share. A process of its own takes a
//! priority for all its threads: on Windows its priority class (below normal, or idle),
//! which every thread's priority is relative to; on Linux and other Unix systems its nice
//! value (10, or 19), set before any thread exists, so whisper's threads inherit it.
//!
//! Only whisper's work moves there: loading the model, choosing its device and the passes.
//! What the engine makes of a pass (sound, music, lines, filters, load) stays in the
//! engine's own process.
//!
//! # The worker
//!
//! `PROGRAM --idn-captions-worker low|lowest`, its standard input and output pipes to the
//! engine; its errors go where the engine's go. A program serves as one by calling
//! [`serve_if_asked`] first thing in its `main` (`idn` does). It says hello first (before
//! it lowers its priority, so a busy machine doesn't hold up the greeting), sets its
//! priority, then answers until its input closes, then exits.
//!
//! # Frames
//!
//! Each way the same: a `u32` little-endian length, then that many bytes: a JSON object
//! on one line ending `\n`, then (a pass's sound) the rest, raw. At most [`MAX_FRAME`]
//! bytes either way; a longer one, or one that can't be read, ends the conversation (a
//! pass is at most 30 s of 16 kHz `f32`, 1.9 MB).
//!
//! # Messages
//!
//! - First, from the worker unasked: `{"op":"hello","program":"idn-captions",
//!   "version":V,"protocol":3}` ([`PROTOCOL`]). A program that doesn't say it within
//!   [`HELLO_WITHIN`] isn't a captions worker (GNU libidn's `idn`, say) and isn't used;
//!   one of another protocol isn't used either (the engine and its worker ship together
//!   in one `idn`). Protocol 2 added `"gpu_device"` to `load` and `devices`, and
//!   `gpus`; protocol 3 added `"timestamps"` and the language `"auto"` to `pass`.
//! - Each request carries an `"id"` (counting up from 1 within a worker's life) and its
//!   answer the same `"id"`; the engine discards answers to requests it gave up on.
//! - `{"op":"load","path":P,"gpu":B,"gpu_device":G}` → `{"ok":true,"device":NAME,
//!   "priority":WHAT}` (`"priority_error":WHY` instead when the priority couldn't be set)
//!   or `{"error":WHY}`. The device is chosen in the worker by the same function as
//!   in-process: with `gpu`, the GPU `G` gives: `"auto"` (a card of its own,
//!   else the CPU), `"integrated"` or `"any"` (any GPU, a built-in one too; a card still
//!   first), a number (that [`Gpu::index`]; one of 100 or more no GPU has is looked for
//!   as a whole number in names) or `{"name":S}` (the first whose name contains `S`,
//!   ignoring case);
//!   missing or unknown: `"auto"` ([`crate::GpuDevice`]). An index or a name not found
//!   adds `"device_note":WHY` (logged by the engine once a process) and takes `"auto"`'s
//!   choice.
//! - `{"op":"devices","gpu":B,"gpu_device":G}` → `{"device":NAME,"gpu":{"index","name",
//!   "discrete","memory_mb"}|null}` (and `"device_note"` as for `load`): the device a load
//!   would choose ("auto" keys its choice on it, and only the worker opens the GPU's
//!   driver).
//! - `{"op":"gpus"}` → `{"gpus":[{"index","name","discrete","memory_mb"}…]}`: the GPUs
//!   whisper can use there, best first, each with its index in ggml's numbering
//!   (`idn captions --list-gpus`).
//! - `{"op":"pass","threads":T,"lang":L,"prompt":S}` (and when measuring
//!   `"max_tokens":M`, `"temperature_inc":X`; for a transcript `"timestamps":true`), the
//!   sound after it as `f32` little-endian 16 kHz mono →
//!   `{"segments":[{"text":S,"no_speech":X,"probs":[X…]}…]}` or `{"error":WHY}`. Each
//!   segment's `probs` leaves out the special tokens (at or above end-of-text). With
//!   `timestamps` the pass is cut where the speech pauses and each segment has `"t0"` and
//!   `"t1"`, its start and end in the pass's sound (ms); with `"lang":"auto"` each has
//!   `"lang"`, the language whisper heard.
//! - `{"op":"abort","id":N}`, no answer of its own: pass `N` (under way, or still to
//!   come) stops as soon as whisper asks, answering `{"error":"stopped"}`
//!   ([`crate::STOPPED`]). Read on a thread of its own while a pass runs.
//!
//! # Slow, stopped, ended
//!
//! A pass not answered within [`crate::EngineConfig::worker_timeout`] is given up on
//! (aborted, its answer discarded when it comes); the worker lives on: slow is not dead,
//! a machine busy with frames is what low priority is for. But one that says nothing at
//! all (not even a late answer) for [`crate::EngineConfig::worker_hung_after`] passes in a
//! row is hung (a stuck GPU driver), and is stopped as one that ended. Only a worker that
//! ends, is hung, sends
//! a frame that can't be read, or whose process is gone is stopped; the engine starts
//! another after [`backoff`] (1 s, 5 s, 30 s, then every 60 s, afresh after 10 minutes
//! up), on the CPU after one that ended loading the model on the GPU, and never runs
//! whisper in its own process for it. Stopping the engine's process waits for nothing:
//! a worker is ended (its input closed, killed a second later) on a thread of its own.

use crate::whisper::{Abort, Local, PassParams, Segment};
use crate::{Gpu, GpuDevice, Priority, STOPPED};
use serde_json::{Value, json};
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

/// The argument that makes a program a captions worker ([`serve_if_asked`]).
pub const FLAG: &str = "--idn-captions-worker";
/// The version of these messages, in the worker's hello.
pub const PROTOCOL: u64 = 3;
/// The longest frame either side takes (8 MiB).
pub const MAX_FRAME: usize = 8 << 20;
/// How long a started worker has to say hello.
pub const HELLO_WITHIN: Duration = Duration::from_secs(5);
/// How long a pass is given to end after a stop (measuring) before its worker is killed.
const STOP_WITHIN: Duration = Duration::from_secs(1);
/// How long a worker whose input is closed has to end before it is killed (on a thread
/// of its own).
const END_WITHIN: Duration = Duration::from_secs(1);
/// A worker up this long before it ends starts the [`backoff`] afresh.
const BACKOFF_RESET: Duration = Duration::from_secs(600);
/// The longest one wait on the caller's thread between looks at the worker.
const POLL: Duration = Duration::from_millis(100);

mod process;
mod remote;
mod serve;
#[cfg(test)]
mod tests;
mod wire;

// The parts, to each other (`use super::*`) and to the rest of the crate as before.
pub(crate) use process::*;
pub(crate) use remote::*;
pub use serve::serve_if_asked;
pub(crate) use serve::*;
pub(crate) use wire::*;
