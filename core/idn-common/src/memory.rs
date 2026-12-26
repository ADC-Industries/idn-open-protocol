//! glibc's allocator kept from holding on to freed memory in programs that run for days
//! (the Node, the switcher, the desk, the Site Manager, the display service). FFmpeg,
//! whisper.cpp and the GPU drivers allocate large buffers through glibc; past glibc's
//! moving mmap threshold (it climbs to 32 MiB) those came from its arenas and left holes
//! it never gave back: memory grew about 160 MB an hour in a long run. A fixed threshold
//! of 256 KiB and at most 4 arenas kept it flat (measurements on the test host,
//! 2026-11-26: glibc's held-free memory +357 MB/h → +7 MB/h).
//!
//! Set in code, first thing in `main`: `GLIBC_TUNABLES` is ignored for setgid programs.
//! Each value is a switch: `IDN_MALLOC_TUNE` (on unless off), `IDN_MALLOC_MMAP_KB`
//! (256), `IDN_MALLOC_ARENAS` (4). Elsewhere than Linux with glibc: nothing.

/// What [`tune`] set: (the mmap threshold in bytes, the most arenas), each `None` where
/// glibc refused it; `None` altogether when off or not glibc. A value out of its range or
/// not a number is said (stderr: no logger yet this early) and its default used.
pub fn tune() -> Option<(Option<usize>, Option<usize>)> {
    if !crate::switches::on("IDN_MALLOC_TUNE") {
        return None;
    }
    let mmap = num("IDN_MALLOC_MMAP_KB", 256, 16..=MMAP_MAX_KB) * 1024;
    let arenas = num("IDN_MALLOC_ARENAS", 4, 1..=64);
    tuned(
        set(Opt::MmapThreshold, mmap).then_some(mmap),
        set(Opt::ArenaMax, arenas).then_some(arenas),
    )
}

/// glibc's largest mmap threshold: `HEAP_MAX_SIZE / 2`, 32 MiB on 64-bit and 512 KiB on
/// 32-bit.
const MMAP_MAX_KB: usize = if usize::BITS == 64 { 32 * 1024 } else { 512 };

fn num(name: &str, default: usize, range: std::ops::RangeInclusive<usize>) -> usize {
    let Some(v) = crate::switches::value(name) else {
        return default;
    };
    match v.trim().parse::<usize>() {
        Ok(n) if range.contains(&n) => n,
        _ => {
            crate::log::log_or_stderr(&format!(
                "{name}={v}: not {}..={}, so {default}",
                range.start(),
                range.end()
            ));
            default
        }
    }
}

fn tuned(mmap: Option<usize>, arenas: Option<usize>) -> Option<(Option<usize>, Option<usize>)> {
    if cfg!(all(target_os = "linux", target_env = "gnu")) {
        Some((mmap, arenas))
    } else {
        None
    }
}

enum Opt {
    MmapThreshold,
    ArenaMax,
}

/// Each setting on its own: one glibc refuses leaves the other made, the refusal said.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn set(opt: Opt, value: usize) -> bool {
    let (param, name) = match opt {
        Opt::MmapThreshold => (libc::M_MMAP_THRESHOLD, "M_MMAP_THRESHOLD"),
        Opt::ArenaMax => (libc::M_ARENA_MAX, "M_ARENA_MAX"),
    };
    // SAFETY: a plain setting of glibc's allocator, made before other threads allocate.
    let ok = unsafe { libc::mallopt(param, value as libc::c_int) } == 1;
    if !ok {
        crate::log::log_or_stderr(&format!("glibc refused {name} = {value}"));
    }
    ok
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn set(_opt: Opt, _value: usize) -> bool {
    false
}

/// The memory glibc holds free given back to the system now (`malloc_trim(0)`: the free
/// pages of every arena, not only the top of the main heap). For a library in a process
/// it doesn't own (where [`tune`] isn't its to call), after a large part of it was let go
/// (an endpoint closed, its threads ended): their arenas keep what was freed resident
/// otherwise. It walks every arena under its lock, so call it off any thread that must
/// not wait. Whether anything was given back; elsewhere than Linux with glibc: nothing,
/// `false`.
pub fn trim() -> bool {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // SAFETY: glibc's own call, safe from any thread at any time.
        unsafe { libc::malloc_trim(0) == 1 }
    }
    #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
    {
        false
    }
}

/// How long after the last ask a [`trim_soon`] trims.
const SETTLE: std::time::Duration = std::time::Duration::from_secs(2);

/// [`trim`] a little after the last ask, on a thread of its own: for work that takes much
/// memory for a moment at times nobody plans (a GPU driver compiling a shader when it is
/// first used). Asks that come while one waits are served by the same trim, so many in a
/// row cost one. Returns at once; elsewhere than Linux with glibc: nothing.
pub fn trim_soon() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        static SOON: Soon = Soon::new();
        SOON.ask(SETTLE, || {
            trim();
        });
    }
}

/// One piece of work done a while after the last ask for it ([`trim_soon`]).
#[cfg_attr(
    not(any(test, all(target_os = "linux", target_env = "gnu"))),
    allow(dead_code)
)]
struct Soon {
    /// Counts the asks.
    asked: std::sync::atomic::AtomicU64,
    /// A thread waits to do the work.
    waiting: std::sync::atomic::AtomicBool,
}

#[cfg_attr(
    not(any(test, all(target_os = "linux", target_env = "gnu"))),
    allow(dead_code)
)]
impl Soon {
    const fn new() -> Soon {
        Soon {
            asked: std::sync::atomic::AtomicU64::new(0),
            waiting: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Does `work` once no ask has come for `settle`. (A thread that can't be started: not
    /// done, and the next ask tries again.)
    fn ask(&'static self, settle: std::time::Duration, work: fn()) {
        use std::sync::atomic::Ordering::SeqCst;
        self.asked.fetch_add(1, SeqCst);
        if self.waiting.swap(true, SeqCst) {
            return;
        }
        let started = std::thread::Builder::new()
            .name("idn-trim".into())
            .spawn(move || {
                loop {
                    let seen = self.asked.load(SeqCst);
                    std::thread::sleep(settle);
                    if self.asked.load(SeqCst) != seen {
                        continue;
                    }
                    work();
                    self.waiting.store(false, SeqCst);
                    // An ask that came during the work found a thread waiting: it is this
                    // one's to serve, unless another has started meanwhile.
                    if self.asked.load(SeqCst) == seen || self.waiting.swap(true, SeqCst) {
                        return;
                    }
                }
            });
        if started.is_err() {
            self.waiting.store(false, SeqCst);
        }
    }
}

#[cfg(test)]
mod tests {
    /// Many asks in a row are one piece of work, done after the last; a later ask is done
    /// too.
    #[test]
    fn asks_in_a_row_are_served_once() {
        use std::sync::atomic::{AtomicU32, Ordering::SeqCst};
        use std::time::Duration;
        static SOON: super::Soon = super::Soon::new();
        static DONE: AtomicU32 = AtomicU32::new(0);
        let work: fn() = || {
            DONE.fetch_add(1, SeqCst);
        };
        for _ in 0..20 {
            SOON.ask(Duration::from_millis(150), work);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(DONE.load(SeqCst), 0, "not before the asks have ended");
        crate::testing::wait_for("the work", Duration::from_secs(10), || {
            DONE.load(SeqCst) == 1 && !SOON.waiting.load(SeqCst)
        });
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!(DONE.load(SeqCst), 1);
        SOON.ask(Duration::from_millis(50), work);
        crate::testing::wait_for("the later one", Duration::from_secs(10), || {
            DONE.load(SeqCst) == 2
        });
    }

    /// The defaults are what glibc takes (unless this test's environment sets its own).
    #[test]
    fn the_defaults_are_set_on_glibc() {
        let ours = ["IDN_MALLOC_TUNE", "IDN_MALLOC_MMAP_KB", "IDN_MALLOC_ARENAS"];
        if ours.iter().any(|n| std::env::var_os(n).is_some()) {
            crate::testing::skip("host", "an IDN_MALLOC_ variable is set");
            return;
        }
        let got = super::tune();
        if cfg!(all(target_os = "linux", target_env = "gnu")) {
            assert_eq!(got, Some((Some(256 * 1024), Some(4))));
        } else {
            assert_eq!(got, None);
        }
    }

    /// A trim after a large allocation is freed runs, and does nothing elsewhere than
    /// glibc.
    #[test]
    fn a_trim_runs() {
        drop(vec![1u8; 8 << 20]);
        let gave = super::trim();
        if !cfg!(all(target_os = "linux", target_env = "gnu")) {
            assert!(!gave);
        }
    }
}
