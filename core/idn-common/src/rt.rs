//! Thread priorities: the audio path first. Plugins' interfaces draw on their chain's main
//! thread. On Linux that thread is kept on one CPU of its own choosing (the highest the
//! process may use) and lowered (`nice` 10, allowed without privileges): measured with
//! LSP's compressor drawing its window under X11, 10–15% of 2 ms blocks came back late
//! while the window was open; lowering the thread alone (even to SCHED_IDLE) didn't change
//! that, keeping it on one CPU did (none late in seven runs of each format). The audio threads ask for
//! real-time scheduling where the system allows it (Linux: an rtprio limit, as `idn-node
//! install` gives the `idn` group and audio distributions the `audio` group, else
//! RealtimeKit, which desktop distributions run for PipeWire; Windows: the multimedia
//! scheduler's "Pro Audio" class, else time-critical), and stay as they are where it doesn't. Real-time is each thread's own: what a real-time thread
//! starts (threads, child programs) starts at normal priority.

use std::sync::atomic::{AtomicU64, Ordering};

/// The calling thread (a chain's main thread, where plugins' windows draw) out of the
/// audio threads' way.
pub fn lower_this_thread() {
    #[cfg(target_os = "linux")]
    // SAFETY: calls about this thread, with cpu_set_t values of our own (zeroed is the empty set).
    unsafe {
        let size = std::mem::size_of::<libc::cpu_set_t>();
        let mut allowed: libc::cpu_set_t = std::mem::zeroed();
        if libc::sched_getaffinity(0, size, &mut allowed) == 0 {
            let n = libc::CPU_COUNT(&allowed);
            // With few CPUs, the audio threads need them all.
            if n >= 4
                && let Some(last) = (0..libc::CPU_SETSIZE as usize)
                    .rev()
                    .find(|&c| libc::CPU_ISSET(c, &allowed))
            {
                let mut one: libc::cpu_set_t = std::mem::zeroed();
                libc::CPU_SET(last, &mut one);
                libc::sched_setaffinity(0, size, &one);
            }
        }
        libc::setpriority(libc::PRIO_PROCESS, libc::gettid() as libc::id_t, 10);
    }
    #[cfg(windows)]
    // SAFETY: the current thread's pseudo-handle; no other preconditions.
    unsafe {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
        };
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}

/// The CPU the calling thread runs on now, from 0 (Linux, and Windows, where a machine with
/// more than 64 has them in groups and this is the number in the thread's; elsewhere
/// `None`). Neither waits nor allocates: a real-time thread may ask.
pub fn cpu_now() -> Option<u32> {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: a plain call about this thread, with no arguments.
        u32::try_from(unsafe { libc::sched_getcpu() }).ok()
    }
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentProcessorNumber() -> u32;
        }
        // SAFETY: a plain call about this thread, with no arguments.
        Some(unsafe { GetCurrentProcessorNumber() })
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    None
}

/// The calling thread below normal priority, on any CPU (a background job that may use
/// several cores at once: work made ahead of need, such as sound coded for a player). On
/// Linux `nice` 10 for this thread only, allowed without privileges; on Windows below
/// normal. Unlike [`lower_this_thread`] it is not kept to one CPU.
pub fn background_this_thread() {
    #[cfg(target_os = "linux")]
    // SAFETY: a plain call about this thread.
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, libc::gettid() as libc::id_t, 10);
    }
    #[cfg(windows)]
    // SAFETY: the current thread's pseudo-handle; no other preconditions.
    unsafe {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
        };
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}

/// This whole process at the lowest priority a program may ask for without privileges, for
/// a helper program that does background work only. Called first of all, before it starts a
/// thread: on Unix `nice` 19, which the threads started after it have too; on Windows the
/// priority class below normal.
pub fn background_this_process() {
    #[cfg(unix)]
    // SAFETY: a plain call about this process (Linux: this thread, the only one yet).
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 19);
    }
    #[cfg(windows)]
    // SAFETY: the current process's pseudo-handle and a documented class.
    unsafe {
        use windows_sys::Win32::System::Threading::{
            BELOW_NORMAL_PRIORITY_CLASS, GetCurrentProcess, SetPriorityClass,
        };
        SetPriorityClass(GetCurrentProcess(), BELOW_NORMAL_PRIORITY_CLASS);
    }
}

/// Very small floats as zero on the calling thread (flush-to-zero and denormals-are-zero):
/// filters and envelopes decaying after silence otherwise run through denormals, many
/// times slower, and plugins expect the host to have set it. For the threads that work on
/// sound, each at its start; never one an application's own work runs on.
pub fn flush_denormals() {
    #[cfg(target_arch = "x86_64")]
    // SAFETY: MXCSR's FTZ (bit 15) and DAZ (bit 6) bits; SSE is part of x86-64.
    unsafe {
        #[allow(deprecated)]
        std::arch::x86_64::_mm_setcsr(std::arch::x86_64::_mm_getcsr() | 0x8040);
    }
    #[cfg(target_arch = "aarch64")]
    // SAFETY: FPCR's FZ bit (24), this thread's only.
    unsafe {
        let mut fpcr: u64;
        std::arch::asm!("mrs {}, fpcr", out(reg) fpcr);
        std::arch::asm!("msr fpcr, {}", in(reg) fpcr | (1 << 24));
    }
}

/// A scheduling parameter of `priority`: zeroed first, as musl's has more fields than
/// glibc's (a struct literal builds on one only).
#[cfg(target_os = "linux")]
fn sched_param(priority: libc::c_int) -> libc::sched_param {
    // SAFETY: a plain C struct of integers; all zeros is valid.
    let mut p: libc::sched_param = unsafe { std::mem::zeroed() };
    p.sched_priority = priority;
    p
}

/// Real-time asks of this process since it started: granted, refused. For a status.
pub fn asks() -> (u64, u64) {
    (
        GRANTED.load(Ordering::Relaxed),
        REFUSED.load(Ordering::Relaxed),
    )
}

static GRANTED: AtomicU64 = AtomicU64::new(0);
static REFUSED: AtomicU64 = AtomicU64::new(0);

/// An ask's answer counted; the first refusal of a process said in the log, with the
/// thread's name (later ones are counted only: [`asks`]).
fn counted(got: bool, thread: &str) -> bool {
    if got {
        GRANTED.fetch_add(1, Ordering::Relaxed);
    } else if REFUSED.fetch_add(1, Ordering::Relaxed) == 0 {
        crate::log::log(&format!(
            "sound: real-time priority was refused for the thread {thread:?} (Linux: no \
             rtprio limit for this account, and no RealtimeKit): the sound threads run at \
             normal priority, and sound can be late or a sound card's buffer run empty \
             while the machine is busy"
        ));
    }
    got
}

/// The calling thread's name, for the log.
fn thread_name() -> String {
    std::thread::current().name().unwrap_or("?").to_owned()
}

/// SCHED_FIFO for the calling thread where an rtprio limit allows it. Not passed on to
/// what the thread starts (threads and child programs start at normal priority: each
/// sound thread asks for itself).
#[cfg(target_os = "linux")]
fn fifo_this_thread() -> bool {
    fifo_at(SOUND)
}

/// The real-time priority of a sound thread.
#[cfg(target_os = "linux")]
const SOUND: libc::c_int = 60;

/// The real-time priority of a sound card's own thread: one step above the other sound
/// threads. Threads of one real-time priority do not interrupt one another, so at the
/// same step the card's thread could wait behind a network thread on its CPU while the
/// card's buffer runs empty.
#[cfg(target_os = "linux")]
const CARD: libc::c_int = SOUND + 1;

/// The real-time priority of a picture thread ([`picture_thread`]): well below the sound's
/// threads and the kernel's own interrupt threads (50).
#[cfg(target_os = "linux")]
const PICTURE: libc::c_int = SOUND - 20;

/// [`fifo_this_thread`] at `priority`.
#[cfg(target_os = "linux")]
fn fifo_at(priority: libc::c_int) -> bool {
    let p = sched_param(priority);
    // SAFETY: a plain call about this thread (0: the caller).
    unsafe { libc::sched_setscheduler(0, libc::SCHED_FIFO | libc::SCHED_RESET_ON_FORK, &p) == 0 }
}

/// As [`audio_this_thread`], but only where the system allows it at once (an rtprio
/// limit on Linux, as the `idn` group's; Windows): never through RealtimeKit, whose ask
/// starts a process. For threads made often (each routed input's network thread).
pub fn audio_this_thread_quick() -> bool {
    #[cfg(target_os = "linux")]
    {
        counted(fifo_this_thread(), &thread_name())
    }
    #[cfg(not(target_os = "linux"))]
    {
        audio_this_thread()
    }
}

/// The calling thread real-time where allowed (else unchanged); whether it is. A refusal
/// is counted ([`asks`]), and the first one said in the log.
pub fn audio_this_thread() -> bool {
    #[cfg(target_os = "linux")]
    {
        // Fails without an rtprio limit; RealtimeKit is asked then.
        // SAFETY: no arguments; this thread's id.
        let got = fifo_this_thread() || rtkit(unsafe { libc::gettid() });
        counted(got, &thread_name())
    }
    #[cfg(windows)]
    {
        // The multimedia scheduler's class first: it keeps the thread ahead of other
        // work. Refused (its service off, its places taken): time-critical priority.
        if pro_audio_this_thread() {
            return counted(true, "");
        }
        // SAFETY: the current thread's pseudo-handle; no other preconditions.
        unsafe {
            use windows_sys::Win32::System::Threading::{
                GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL,
            };
            counted(
                SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL) != 0,
                &thread_name(),
            )
        }
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    false
}

/// [`audio_this_thread`] for a thread that must not wait (a sound card's callback, a
/// clock): what the system allows at once is done here; where that is refused on Linux,
/// RealtimeKit is asked for this thread from a thread of its own, so the caller goes on
/// at once and becomes real-time a moment later (or not: counted and said as there).
/// Such a thread must block now and then (the limit RealtimeKit asks for: 200 ms of work
/// without blocking at most).
pub fn audio_this_thread_from_callback() {
    audio_this_thread_then(|_| {});
}

/// [`audio_this_thread_from_callback`], with `done` told whether the thread is real-time:
/// at once on this thread, or a moment later on the asking thread.
pub fn audio_this_thread_then(done: impl FnOnce(bool) + Send + 'static) {
    #[cfg(target_os = "linux")]
    {
        if fifo_this_thread() {
            done(counted(true, ""));
            return;
        }
        // SAFETY: no arguments; this thread's id.
        let tid = unsafe { libc::gettid() };
        let name = thread_name();
        // (Handed to the asking thread behind a lock: when that thread can't be made, it
        // is still here to be told.)
        let done = std::sync::Arc::new(std::sync::Mutex::new(Some(done)));
        let theirs = done.clone();
        let asking = std::thread::Builder::new()
            .name("idn-rt-ask".into())
            .spawn(move || {
                let got = counted(rtkit(tid), &name);
                let f = theirs.lock().unwrap_or_else(|e| e.into_inner()).take();
                if let Some(f) = f {
                    f(got);
                }
            });
        if asking.is_err() {
            let got = counted(false, &thread_name());
            let f = done.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(f) = f {
                f(got);
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        done(audio_this_thread());
    }
}

/// How a sound thread may ask for its priority ([`sound_thread`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ask {
    /// The thread may wait for the answer: one made once, that has not begun its work.
    MayWait,
    /// Only what the system gives at once: a thread of a kind that is made often.
    AtOnce,
    /// The thread must go on at once and may be answered a moment later: a sound
    /// clock.
    FromCallback,
    /// As [`Ask::FromCallback`], for a sound card's own thread (its callback): where the
    /// system gives real-time priority at once (Linux, an rtprio limit of 61 or more),
    /// one step above the other sound threads, so none of them holds it up.
    Card,
}

/// Makes the calling thread a sound thread, the one way for all of them: very small
/// floats count as zero ([`flush_denormals`]), and the thread asks for the system's class
/// for sound (Linux: real-time, by an rtprio limit or RealtimeKit; Windows: the
/// multimedia scheduler's "Pro Audio" class, else time-critical priority). Call it once,
/// on the thread, before its work.
///
/// Gives whether the thread has the class now. With [`Ask::FromCallback`] the answer may
/// still come: `false` then only says "not yet". A refusal is counted and said as for
/// [`audio_this_thread`].
pub fn sound_thread(ask: Ask) -> bool {
    flush_denormals();
    match ask {
        Ask::MayWait => audio_this_thread(),
        Ask::AtOnce => audio_this_thread_quick(),
        #[cfg(target_os = "linux")]
        Ask::Card if fifo_at(CARD) => counted(true, ""),
        Ask::FromCallback | Ask::Card => {
            let got = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let told = got.clone();
            audio_this_thread_then(move |is| told.store(is, Ordering::Relaxed));
            got.load(Ordering::Relaxed)
        }
    }
}

/// The calling thread, which hands on pictures at their time, ahead of the machine's
/// ordinary work and behind its sound; whether it is. For a thread that mostly sleeps and
/// waits: one that computes whole pictures would take a CPU from everything else. Given
/// back with [`normal_this_thread`].
///
/// Linux: real-time below the sound threads, and only where an rtprio limit gives the
/// sound its own at once. Never through RealtimeKit: its limit on real-time work counts
/// for the whole process, so that a picture that took long would cost the sound threads
/// their priority. Windows: the highest of the ordinary priorities. Elsewhere, and where
/// it is refused, the thread stays as it is; not counted in [`asks`], which are the
/// sound's.
pub fn picture_thread() -> bool {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: a plain call with a struct of our own (zeroed is valid).
        let unlimited = unsafe {
            let mut lim: libc::rlimit = std::mem::zeroed();
            libc::getrlimit(libc::RLIMIT_RTTIME, &mut lim) == 0
                && lim.rlim_cur == libc::RLIM_INFINITY
        };
        // (The sound's first: where that is refused, the sound goes through RealtimeKit.)
        if unlimited && fifo_at(SOUND) {
            if fifo_at(PICTURE) {
                return true;
            }
            normal_this_thread();
        }
        false
    }
    #[cfg(windows)]
    // SAFETY: the current thread's pseudo-handle; no other preconditions.
    unsafe {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
        };
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) != 0
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    false
}

/// Starts a thread named `name` that is a sound thread ([`sound_thread`], asked with
/// `ask`) before `work` runs on it.
pub fn spawn_sound_thread<T: Send + 'static>(
    name: &str,
    ask: Ask,
    work: impl FnOnce() -> T + Send + 'static,
) -> std::io::Result<std::thread::JoinHandle<T>> {
    std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(move || {
            sound_thread(ask);
            work()
        })
}

#[cfg(windows)]
thread_local! {
    /// This thread's place in the multimedia scheduler's class (null: none), kept to give
    /// it back ([`normal_this_thread`]).
    static MM_TASK: std::cell::Cell<*mut core::ffi::c_void> =
        const { std::cell::Cell::new(std::ptr::null_mut()) };
}

/// The calling thread in the multimedia scheduler's "Pro Audio" class, which the system
/// keeps ahead of other work until the thread ends or gives its place back
/// ([`normal_this_thread`]). Whether it is.
#[cfg(windows)]
fn pro_audio_this_thread() -> bool {
    use windows_sys::Win32::System::Threading::AvSetMmThreadCharacteristicsW;
    if !MM_TASK.get().is_null() {
        return true;
    }
    let class: Vec<u16> = "Pro Audio\0".encode_utf16().collect();
    let mut index = 0u32;
    // SAFETY: a NUL-ended wide string and a place for the task's index, both alive for
    // the call. The handle is the thread's own until it is given back or the thread ends.
    let task = unsafe { AvSetMmThreadCharacteristicsW(class.as_ptr(), &mut index) };
    MM_TASK.set(task);
    !task.is_null()
}

/// The calling thread back to normal priority (from [`audio_this_thread`]); whether it is
/// at normal priority after. (Real-time through RealtimeKit can't be left by a plain ask:
/// the kernel refuses to drop the "not passed on" mark with it, so the mark is kept.)
pub fn normal_this_thread() -> bool {
    #[cfg(target_os = "linux")]
    // SAFETY: plain calls about this thread (0: the caller).
    unsafe {
        let p = sched_param(0);
        let keep = libc::sched_getscheduler(0).max(0) & libc::SCHED_RESET_ON_FORK;
        libc::sched_setscheduler(0, libc::SCHED_OTHER | keep, &p);
        libc::sched_getscheduler(0) & !libc::SCHED_RESET_ON_FORK == libc::SCHED_OTHER
    }
    #[cfg(windows)]
    // SAFETY: the current thread's pseudo-handle; no other preconditions.
    unsafe {
        use windows_sys::Win32::System::Threading::{
            AvRevertMmThreadCharacteristics, GetCurrentThread, SetThreadPriority,
            THREAD_PRIORITY_NORMAL,
        };
        // (Its place in the multimedia scheduler's class first: the scheduler would set
        // the priority again.)
        let task = MM_TASK.replace(std::ptr::null_mut());
        let left = task.is_null() || AvRevertMmThreadCharacteristics(task) != 0;
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_NORMAL) != 0 && left
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    true
}

/// The threads made real-time through RealtimeKit (their ids; 0: free), for
/// [`over_limit`]. A thread that ends leaves its place ([`Listed`], [`list`]).
#[cfg(target_os = "linux")]
static LISTED: [std::sync::atomic::AtomicI32; 64] =
    [const { std::sync::atomic::AtomicI32::new(0) }; 64];

/// Set by [`over_limit`]: taken (and cleared) by [`limit_reached`].
#[cfg(target_os = "linux")]
static OVER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether the process came near its real-time CPU limit since the last ask here, and its
/// real-time threads were put back to normal priority for it (RealtimeKit only: a thread
/// worked without blocking for half the time the kernel allows before it stops the
/// process). For the log of whoever runs a sound thread. Always `false` off Linux.
pub fn limit_reached() -> bool {
    #[cfg(target_os = "linux")]
    {
        OVER.swap(false, Ordering::Relaxed)
    }
    #[cfg(not(target_os = "linux"))]
    false
}

/// SIGXCPU's handler: the soft real-time CPU limit was reached by one of the real-time
/// threads (the signal doesn't say which, and comes to any thread). Every listed thread
/// goes back to normal priority, so none reaches the hard limit, where the kernel stops
/// the whole process. Only calls that are safe in a signal handler.
#[cfg(target_os = "linux")]
extern "C" fn over_limit(_: libc::c_int) {
    // The thread interrupted may be between a call and its look at `errno`.
    // SAFETY: the thread's own `errno`.
    let errno = unsafe { *libc::__errno_location() };
    for t in &LISTED {
        let tid = t.load(Ordering::Relaxed);
        if tid > 0 {
            // SAFETY: a plain system call with a parameter of our own.
            unsafe {
                let p: libc::sched_param = std::mem::zeroed();
                libc::sched_setscheduler(tid, libc::SCHED_OTHER | libc::SCHED_RESET_ON_FORK, &p);
            }
        }
    }
    OVER.store(true, Ordering::Relaxed);
    // SAFETY: as above.
    unsafe { *libc::__errno_location() = errno };
}

/// A thread's place in [`LISTED`], freed when the thread ends.
#[cfg(target_os = "linux")]
struct Listed(std::cell::Cell<Option<usize>>);

#[cfg(target_os = "linux")]
impl Drop for Listed {
    fn drop(&mut self) {
        if let Some(i) = self.0.get() {
            LISTED[i].store(0, Ordering::Relaxed);
        }
    }
}

#[cfg(target_os = "linux")]
thread_local! {
    static MINE: Listed = const { Listed(std::cell::Cell::new(None)) };
}

/// Lists thread `tid` for [`over_limit`]; `false` when the list is full. When called on
/// the thread itself its place is freed at its end; listed from another thread
/// ([`audio_this_thread_from_callback`]) it is freed by a later call here, once that
/// thread is gone (it used to stay for good: after 64 such threads no other was made
/// real-time).
#[cfg(target_os = "linux")]
fn list(tid: libc::pid_t) -> bool {
    for t in &LISTED {
        let was = t.load(Ordering::Relaxed);
        if was > 0 && was != tid && gone(was) {
            // (Unless another call here freed it, and it is taken again.)
            let _ = t.compare_exchange(was, 0, Ordering::Relaxed, Ordering::Relaxed);
        }
    }
    if LISTED.iter().any(|t| t.load(Ordering::Relaxed) == tid) {
        return true;
    }
    for (i, t) in LISTED.iter().enumerate() {
        if t.compare_exchange(0, tid, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        {
            // SAFETY: no arguments; this thread's id.
            if tid == unsafe { libc::gettid() } {
                let _ = MINE.try_with(|m| m.0.set(Some(i)));
            }
            return true;
        }
    }
    false
}

/// Whether this process has no thread `tid` (any more).
#[cfg(target_os = "linux")]
fn gone(tid: libc::pid_t) -> bool {
    // SAFETY: signal 0 is never delivered: only whether the thread is there.
    let r = unsafe { libc::syscall(libc::SYS_tgkill, libc::getpid(), tid, 0 as libc::c_int) };
    r != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

/// The process's real-time CPU limit for RealtimeKit: the hard limit at most `rttime` µs,
/// and the soft one at half of it with [`over_limit`] behind it where no one else handles
/// SIGXCPU (else soft = hard: as the kernel then stops the process at once, the loops'
/// own blocking is all there is). Whether the limit is set.
#[cfg(target_os = "linux")]
fn limit_rttime(rttime: u64) -> bool {
    // SAFETY: plain calls about this process, with structs of our own (zeroed is valid).
    unsafe {
        let mut lim: libc::rlimit = std::mem::zeroed();
        let unset = libc::getrlimit(libc::RLIMIT_RTTIME, &mut lim) != 0
            || lim.rlim_max == libc::RLIM_INFINITY
            || lim.rlim_max > rttime;
        if unset {
            lim.rlim_max = rttime;
        }
        let mut old: libc::sigaction = std::mem::zeroed();
        let ours = over_limit as extern "C" fn(libc::c_int) as libc::sighandler_t;
        let handled = libc::sigaction(libc::SIGXCPU, std::ptr::null(), &mut old) == 0
            && (old.sa_sigaction == ours
                || (old.sa_sigaction == libc::SIG_DFL && {
                    let mut new: libc::sigaction = std::mem::zeroed();
                    new.sa_sigaction = ours;
                    new.sa_flags = libc::SA_RESTART;
                    libc::sigemptyset(&mut new.sa_mask);
                    libc::sigaction(libc::SIGXCPU, &new, std::ptr::null_mut()) == 0
                }));
        let soft = if handled {
            (lim.rlim_max / 2).max(1)
        } else {
            lim.rlim_max
        };
        if !unset && lim.rlim_cur == soft {
            return true;
        }
        lim.rlim_cur = soft;
        libc::setrlimit(libc::RLIMIT_RTTIME, &lim) == 0
    }
}

/// Why RealtimeKit's limits aren't known.
#[cfg(target_os = "linux")]
enum Unanswered {
    /// There is nothing to ask with (no `busctl` on this machine).
    NoMeans,
    /// No answer, or a refusal: the bus or RealtimeKit isn't up yet, is busy, or isn't
    /// there.
    NotNow,
}

/// RealtimeKit's limits, as this process learned them (its highest priority, the most
/// real-time CPU time in µs): asked once when answered. Without an answer they are asked
/// for again by a later thread's ask, after a wait that grows from a minute to 30: a
/// program started before the bus is up gets its priority later.
#[cfg(target_os = "linux")]
struct RtkitLimits {
    known: Option<(i64, u64)>,
    /// Never asked again.
    no_means: bool,
    /// Not asked before this.
    again: Option<std::time::Instant>,
    waits: crate::backoff::Backoff,
}

#[cfg(target_os = "linux")]
impl RtkitLimits {
    fn new() -> RtkitLimits {
        use std::time::Duration;
        RtkitLimits {
            known: None,
            no_means: false,
            again: None,
            waits: crate::backoff::Backoff::new(
                Duration::from_secs(60),
                Duration::from_secs(30 * 60),
            ),
        }
    }

    /// The limits; `ask`ed for at `now` where they aren't known and it is time to.
    fn get(
        &mut self,
        now: std::time::Instant,
        ask: impl FnOnce() -> Result<(i64, u64), Unanswered>,
    ) -> Option<(i64, u64)> {
        if self.known.is_some() || self.no_means || self.again.is_some_and(|t| now < t) {
            return self.known;
        }
        match ask() {
            Ok(limits) => self.known = Some(limits),
            Err(Unanswered::NoMeans) => self.no_means = true,
            Err(Unanswered::NotNow) => self.again = Some(now + self.waits.next()),
        }
        self.known
    }
}

/// Real-time for the calling thread through RealtimeKit (D-Bus, by `busctl`), as PipeWire
/// gets it on desktop distributions without an rtprio limit: at most its priority (20 by
/// default), and only for a process that limits its real-time CPU time (RLIMIT_RTTIME,
/// at most its 200 ms) — past that without blocking the kernel stops the process, so a
/// real-time loop must block now and then (the mixer's clock sleeps every block, and a
/// microsecond when late). Thread `tid` of this process: the caller, or another one
/// (the ask names the thread, so it need not wait for it itself). Whether that thread is
/// real-time after.
#[cfg(target_os = "linux")]
fn rtkit(tid: libc::pid_t) -> bool {
    use crate::cmd::RunWithin as _;
    use std::process::Command;
    const DEST: [&str; 3] = [
        "org.freedesktop.RealtimeKit1",
        "/org/freedesktop/RealtimeKit1",
        "org.freedesktop.RealtimeKit1",
    ];
    let get = |name: &str| -> Result<i64, Unanswered> {
        let out = Command::new("busctl")
            .args(["--system", "--timeout=3", "get-property"])
            .args(DEST)
            .arg(name)
            .output_within(std::time::Duration::from_secs(5))
            .map_err(|e| match e.kind() {
                std::io::ErrorKind::NotFound => Unanswered::NoMeans,
                _ => Unanswered::NotNow,
            })?;
        // "i 20" / "x 200000"
        out.status
            .success()
            .then(|| {
                String::from_utf8_lossy(&out.stdout)
                    .split_whitespace()
                    .nth(1)?
                    .parse()
                    .ok()
            })
            .flatten()
            .ok_or(Unanswered::NotNow)
    };
    // (Each ask can wait 3 s on a busy bus, on the thread being made real-time: not at
    // every thread's.)
    static LIMITS: std::sync::Mutex<Option<RtkitLimits>> = std::sync::Mutex::new(None);
    let limits = LIMITS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(RtkitLimits::new)
        .get(std::time::Instant::now(), || {
            let prio = get("MaxRealtimePriority")?;
            if prio <= 0 {
                return Err(Unanswered::NotNow);
            }
            let rttime = get("RTTimeUSecMax").unwrap_or(200_000).clamp(1, 200_000) as u64;
            Ok((prio, rttime))
        });
    let Some((prio, rttime)) = limits else {
        return false;
    };
    // (Listed first: once real-time, it is put back at the soft limit.)
    if !limit_rttime(rttime) || !list(tid) {
        return false;
    }
    let pid = std::process::id();
    let asked = Command::new("busctl")
        .args(["--system", "--timeout=3", "call"])
        .args(DEST)
        .args(["MakeThreadRealtimeWithPID", "ttu"])
        .args([pid.to_string(), tid.to_string(), prio.min(60).to_string()])
        .output_within(std::time::Duration::from_secs(5))
        .is_ok_and(|o| o.status.success());
    // SAFETY: a plain call about a thread of this process.
    asked
        && matches!(
            unsafe { libc::sched_getscheduler(tid) } & !libc::SCHED_RESET_ON_FORK,
            libc::SCHED_FIFO | libc::SCHED_RR
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A thread at normal priority is at normal priority after the ask, and says so.
    #[test]
    fn a_normal_thread_stays_normal() {
        std::thread::spawn(|| assert!(normal_this_thread()))
            .join()
            .unwrap();
    }

    /// A picture thread is below the sound's where the system gives it anything, and as it
    /// was where not; back to normal either way, and not counted as a sound thread.
    #[test]
    fn a_picture_thread_is_below_the_sounds() {
        std::thread::spawn(|| {
            let got = picture_thread();
            #[cfg(target_os = "linux")]
            // SAFETY: plain calls about this thread, with a struct of our own.
            unsafe {
                let mut p = sched_param(0);
                assert_eq!(libc::sched_getparam(0, &mut p), 0);
                assert_eq!(p.sched_priority, if got { PICTURE } else { 0 });
                assert!(p.sched_priority < SOUND);
            }
            let _ = got;
            assert!(normal_this_thread());
        })
        .join()
        .unwrap();
    }

    /// Floats too small for a normal number are zero as a result and as an input on the
    /// thread that asked, and only there.
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    #[test]
    fn very_small_floats_become_zero() {
        use std::hint::black_box;
        // (A result too small; an input too small whose result isn't.)
        fn result() -> f32 {
            black_box(black_box(f32::MIN_POSITIVE) * black_box(0.5))
        }
        fn input() -> f32 {
            black_box(black_box(f32::from_bits(0x0040_0000)) * black_box(4.0))
        }
        std::thread::spawn(|| {
            assert!(result() != 0.0 && input() != 0.0, "before");
            flush_denormals();
            assert_eq!((result(), input()), (0.0, 0.0));
            assert_eq!(black_box(3.0f32) * black_box(0.5), 1.5);
        })
        .join()
        .unwrap();
        assert!(result() != 0.0 && input() != 0.0, "another thread");
    }

    /// A background thread is below normal, the one that started it as it was.
    #[cfg(target_os = "linux")]
    #[test]
    fn background_lowers_this_thread_only() {
        // SAFETY: plain calls about this thread.
        let nice =
            || unsafe { libc::getpriority(libc::PRIO_PROCESS, libc::gettid() as libc::id_t) };
        let before = nice();
        if before >= 10 {
            return crate::testing::skip("host", "the tests already run at a low priority");
        }
        let lowered = std::thread::spawn(move || {
            background_this_thread();
            nice()
        });
        assert_eq!(lowered.join().unwrap(), 10);
        assert_eq!(nice(), before);
    }

    /// A thread listed for the limit's handler leaves its place when it ends, and is
    /// listed once however often it asks.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_listed_thread_leaves_its_place_at_its_end() {
        let tid = std::thread::spawn(|| {
            // SAFETY: no arguments; this thread's id.
            let tid = unsafe { libc::gettid() };
            assert!(list(tid) && list(tid));
            let places = LISTED
                .iter()
                .filter(|t| t.load(Ordering::Relaxed) == tid)
                .count();
            assert_eq!(places, 1);
            tid
        })
        .join()
        .unwrap();
        assert!(LISTED.iter().all(|t| t.load(Ordering::Relaxed) != tid));
    }

    /// A thread listed by another one leaves its place too, at a later listing after its
    /// end (its place used to be lost for good).
    #[cfg(target_os = "linux")]
    #[test]
    fn a_thread_listed_by_another_leaves_its_place() {
        // SAFETY: no arguments; this thread's id.
        let me = || unsafe { libc::gettid() };
        let (tell, told) = std::sync::mpsc::channel();
        let (end, ended) = std::sync::mpsc::channel::<()>();
        let theirs = std::thread::spawn(move || {
            tell.send(me()).unwrap();
            let _ = ended.recv();
        });
        let tid = told.recv().unwrap();
        let listed = || LISTED.iter().any(|t| t.load(Ordering::Relaxed) == tid);
        let another = || std::thread::spawn(move || list(me())).join().unwrap();
        assert!(list(tid));
        assert!(another() && listed(), "it runs");
        drop(end);
        theirs.join().unwrap();
        // (The kernel lets go of its id a moment after the join.)
        for _ in 0..200 {
            assert!(another());
            if !listed() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("its place was not freed");
    }

    /// RealtimeKit not answering is asked again after a while, later each time; an answer
    /// is kept, and so is that there is nothing to ask with.
    #[cfg(target_os = "linux")]
    #[test]
    fn limits_not_answered_are_asked_again_later() {
        use std::time::{Duration, Instant};
        let mut l = RtkitLimits::new();
        let start = Instant::now();
        let at = |s: u64| start + Duration::from_secs(s);
        assert_eq!(l.get(at(0), || Err(Unanswered::NotNow)), None);
        assert_eq!(l.get(at(59), || panic!("asked too soon")), None);
        assert_eq!(l.get(at(60), || Err(Unanswered::NotNow)), None);
        assert_eq!(l.get(at(179), || panic!("asked too soon")), None);
        assert_eq!(l.get(at(180), || Ok((20, 200_000))), Some((20, 200_000)));
        assert_eq!(
            l.get(at(9999), || panic!("known already")),
            Some((20, 200_000))
        );
        let mut l = RtkitLimits::new();
        assert_eq!(l.get(at(0), || Err(Unanswered::NoMeans)), None);
        assert_eq!(l.get(at(99_999), || panic!("nothing to ask with")), None);
    }

    /// The answer of an ask from a callback reaches `done` once, whatever the system
    /// allows.
    #[test]
    fn an_ask_from_a_callback_is_answered_once() {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            audio_this_thread_then(move |got| tx.send(got).unwrap());
            // (Back to normal where it was given: nothing real-time is left to the test run.)
            std::thread::sleep(std::time::Duration::from_millis(1));
        })
        .join()
        .unwrap();
        assert!(rx.recv_timeout(std::time::Duration::from_secs(30)).is_ok());
        assert!(
            rx.recv_timeout(std::time::Duration::from_millis(50))
                .is_err()
        );
    }
}
