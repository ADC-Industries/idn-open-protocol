//! The worker's side: a program started as a captions worker serves the engine's
//! requests on its standard input and output, at its priority.

use super::*;

/// Serves as a captions worker when this program was started as one (its first argument
/// [`FLAG`], by an [`crate::Engine`]), then exits the process once its input closes.
/// Otherwise returns at once. Call it first thing in `main`, before any thread is
/// started: on Linux the priority it sets is inherited only by threads started after.
///
/// `idn` calls it; an embedder whose own program should be the worker (an embedding application) calls it
/// in its `main` and sets [`crate::EngineConfig::worker`] to `std::env::current_exe()`.
pub fn serve_if_asked() {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(std::ffi::OsStr::new(FLAG)) {
        return;
    }
    let level = match args.next().and_then(|a| a.into_string().ok()).as_deref() {
        Some("lowest") => Priority::Lowest,
        _ => Priority::Low,
    };
    let Ok((input, mut output)) = protocol_pipes() else {
        idn_common::log::exit(1)
    };
    // Hello first, at the priority it was started with (a busy machine would otherwise
    // hold up the greeting past the engine's patience). No thread exists yet.
    if output
        .write_all(&encode(&hello(), &[]))
        .and_then(|()| output.flush())
        .is_err()
    {
        idn_common::log::exit(1)
    }
    // Then the priority: still before any thread exists.
    let priority = set_priority(level);
    serve(input, output, priority);
    idn_common::log::exit(0)
}

/// This process's standard input and output for the frames, standard output then pointed
/// at standard error, so nothing whisper or a library prints can land among the frames.
pub(super) fn protocol_pipes() -> io::Result<(Box<dyn Read + Send>, Box<dyn Write + Send>)> {
    #[cfg(unix)]
    {
        use std::os::fd::FromRawFd;
        // SAFETY: plain descriptor calls on this process's own standard descriptors; the
        // new descriptor (close-on-exec, 3 or above) is owned by the `File` alone.
        let out = unsafe {
            let fd = libc::fcntl(1, libc::F_DUPFD_CLOEXEC, 3);
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::dup2(2, 1) < 0 {
                let e = io::Error::last_os_error();
                libc::close(fd);
                return Err(e);
            }
            std::fs::File::from_raw_fd(fd)
        };
        Ok((Box::new(io::stdin()), Box::new(out)))
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::FromRawHandle;
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::System::Console::{
            GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
        };
        // SAFETY: this process's standard handles. The original output handle is owned by
        // the `File` from here on: the standard output slot is given standard error's
        // handle, so Rust's and Windows' own writes to "standard output" go there. (The C
        // runtime's descriptor 1 keeps the original: whisper's and ggml's messages go to
        // their log hooks, not to it.)
        let out = unsafe {
            let h = GetStdHandle(STD_OUTPUT_HANDLE);
            if h.is_null() || h == INVALID_HANDLE_VALUE {
                return Err(io::Error::other("no standard output"));
            }
            if SetStdHandle(STD_OUTPUT_HANDLE, GetStdHandle(STD_ERROR_HANDLE)) == 0 {
                return Err(io::Error::last_os_error());
            }
            std::fs::File::from_raw_handle(h as _)
        };
        Ok((Box::new(io::stdin()), Box::new(out)))
    }
    #[cfg(not(any(unix, windows)))]
    {
        Ok((Box::new(io::stdin()), Box::new(io::stdout())))
    }
}

/// What [`set_priority`] did: what this process runs at, or why it couldn't.
pub(crate) type PriorityGot = Result<String, String>;

/// This process at `level`, for itself and every thread it starts after: what it is now.
pub(super) fn set_priority(level: Priority) -> PriorityGot {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{
            BELOW_NORMAL_PRIORITY_CLASS, GetCurrentProcess, IDLE_PRIORITY_CLASS, SetPriorityClass,
        };
        let (class, name) = match level {
            Priority::Lowest => (IDLE_PRIORITY_CLASS, "idle priority class"),
            _ => (BELOW_NORMAL_PRIORITY_CLASS, "below normal priority class"),
        };
        // SAFETY: the current process's pseudo-handle and a documented class.
        if unsafe { SetPriorityClass(GetCurrentProcess(), class) } != 0 {
            Ok(name.to_owned())
        } else {
            Err(format!("{name}: {}", io::Error::last_os_error()))
        }
    }
    #[cfg(unix)]
    {
        let want: libc::c_int = match level {
            Priority::Lowest => 19,
            _ => 10,
        };
        // SAFETY: plain calls about this process (Linux: this thread, the only one yet;
        // threads started after inherit its nice value).
        unsafe {
            let now = libc::getpriority(libc::PRIO_PROCESS, 0);
            if now >= want {
                return Ok(format!("nice {now} (already as low)"));
            }
            if libc::setpriority(libc::PRIO_PROCESS, 0, want) == 0 {
                Ok(format!("nice {want}"))
            } else {
                Err(format!(
                    "nice {want}: {} (it stays at {now})",
                    io::Error::last_os_error()
                ))
            }
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = level;
        Err("not on this system".to_owned())
    }
}

/// Answers frames from `input` on `output` until `input` ends. Passes run on the calling
/// thread; a thread of its own reads the input meanwhile (an abort comes during a pass).
pub(crate) fn serve(
    mut input: Box<dyn Read + Send>,
    mut output: Box<dyn Write + Send>,
    priority: PriorityGot,
) {
    // Passes up to this one are to stop (`abort`); all once the input has ended.
    let abort_upto = Arc::new(AtomicU64::new(0));
    let (tx, rx) = mpsc::channel::<Frame>();
    {
        let abort_upto = abort_upto.clone();
        std::thread::spawn(move || {
            while let Ok(Some((h, payload))) = read_frame(&mut input, MAX_FRAME) {
                if h["op"] == "abort" {
                    abort_upto.fetch_max(h["id"].as_u64().unwrap_or(0), Ordering::Relaxed);
                } else if tx.send((h, payload)).is_err() {
                    break;
                }
            }
            // Ended (or a frame that can't be read: nothing after it can be): the pass
            // under way stops, and the loop below ends once it has answered what came.
            abort_upto.store(u64::MAX, Ordering::Relaxed);
        });
    }
    let mut local: Option<Local> = None;
    for (h, payload) in rx {
        let mut answer = match h["op"].as_str() {
            Some("load") => {
                // (A second load replaces the first: its memory let go first.)
                local = None;
                let path = PathBuf::from(h["path"].as_str().unwrap_or_default());
                let choice = gpu_device_of(&h["gpu_device"]);
                match Local::load(&path, h["gpu"].as_bool().unwrap_or(true), &choice) {
                    Ok(l) => {
                        let mut a = json!({"ok": true, "device": l.device});
                        if let Some(note) = &l.note {
                            a["device_note"] = json!(note);
                        }
                        match &priority {
                            Ok(p) => a["priority"] = json!(p),
                            Err(e) => a["priority_error"] = json!(e),
                        }
                        local = Some(l);
                        a
                    }
                    Err(e) => json!({"error": e}),
                }
            }
            Some("devices") => {
                let (g, note) = crate::device(
                    h["gpu"].as_bool().unwrap_or(true),
                    &gpu_device_of(&h["gpu_device"]),
                );
                let mut a =
                    json!({"device": crate::device_name(g.as_ref()), "gpu": gpu_json(g.as_ref())});
                if let Some(note) = note {
                    a["device_note"] = json!(note);
                }
                a
            }
            Some("gpus") => {
                json!({"gpus": crate::gpus().iter().map(|g| gpu_json(Some(g))).collect::<Vec<_>>()})
            }
            Some("pass") => match (&mut local, audio_from(&payload)) {
                (None, _) => json!({"error": "no model loaded"}),
                (_, Err(e)) => json!({"error": e}),
                (Some(l), Ok(audio)) => {
                    let id = h["id"].as_u64().unwrap_or(u64::MAX);
                    let upto = abort_upto.clone();
                    let abort: Abort = Arc::new(move || upto.load(Ordering::Relaxed) >= id);
                    match l.pass(&pass_params_of(&h), &audio, Some(abort)) {
                        Ok(segs) => {
                            json!({"segments": segs.iter().map(segment_json).collect::<Vec<_>>()})
                        }
                        Err(e) => json!({"error": e}),
                    }
                }
            },
            other => json!({"error": format!("unknown op {other:?}")}),
        };
        answer["id"] = h["id"].clone();
        if output
            .write_all(&encode(&answer, &[]))
            .and_then(|()| output.flush())
            .is_err()
        {
            break;
        }
    }
}
