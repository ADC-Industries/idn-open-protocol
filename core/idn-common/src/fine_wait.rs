//! A sound thread's timed wait: until a time, or until another thread wakes it, as fine as
//! the system allows ([`FineWait`]).
//!
//! Everywhere but on Windows that is the thread parked with a limit. On Windows such a wait
//! ends with the system's timer, whose steps are 15.6 ms long unless a program asks for
//! shorter ones: a desk's blocks then start 8 ms late on average. There it is a
//! high-resolution timer (Windows 10 1803 and later) waited for together with an event that
//! whoever wakes the thread sets. It needs no shorter steps for the whole process, so it
//! costs no power beside the wakes themselves. Where Windows refuses it, or it fails later,
//! the thread is parked as elsewhere, with steps of 1 ms asked for while the wait is kept.

use std::thread::Thread;
use std::time::Duration;

/// How fine a [`FineWait`] is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Timer {
    /// The system's own timed wait: fine as it is (every system but Windows).
    #[default]
    System,
    /// Windows' high-resolution timer: half a millisecond or so.
    HighResolution,
    /// Windows' ordinary timer in steps of 1 ms.
    Millisecond,
    /// Windows' ordinary timer as it is: in steps of up to 15.6 ms.
    Coarse,
}

impl Timer {
    /// As a status names it.
    pub fn name(self) -> &'static str {
        match self {
            Timer::System => "system",
            Timer::HighResolution => "high_resolution",
            Timer::Millisecond => "1ms",
            Timer::Coarse => "coarse",
        }
    }

    /// Whether the timer itself makes a thread run a millisecond or more late.
    pub fn is_coarse(self) -> bool {
        matches!(self, Timer::Millisecond | Timer::Coarse)
    }
}

/// Wakes the thread of a [`FineWait`]: neither waits nor allocates, for a sound card's
/// callback. A wake while the thread isn't waiting ends its next wait at once.
#[derive(Clone)]
pub struct Waker {
    thread: Thread,
    #[cfg(windows)]
    shared: std::sync::Arc<win::Shared>,
}

impl Waker {
    pub fn wake(&self) {
        // (Both: the thread may have gone over to being parked.)
        #[cfg(windows)]
        self.shared.set_event();
        self.thread.unpark();
    }

    /// How fine the thread's wait is now.
    pub fn timer(&self) -> Timer {
        #[cfg(windows)]
        {
            self.shared.timer()
        }
        #[cfg(not(windows))]
        {
            Timer::System
        }
    }
}

/// The timed wait of the thread that makes it, for that thread only.
pub struct FineWait {
    waker: Waker,
    /// The high-resolution timer (`None`: refused, or it failed).
    #[cfg(windows)]
    timer: Option<win::Handle>,
    /// The steps of 1 ms asked for without it.
    #[cfg(windows)]
    steps: Option<win::ShortSteps>,
}

impl FineWait {
    /// For the calling thread. Asks the system for what it needs: before the first wait.
    pub fn here() -> Self {
        let thread = std::thread::current();
        #[cfg(windows)]
        {
            win::keep_timers_fine();
            let event = win::Handle::event();
            let timer = event.as_ref().and_then(|_| win::Handle::timer());
            let steps = match timer {
                Some(_) => None,
                None => win::ShortSteps::ask(),
            };
            let kind = match (&timer, &steps) {
                (Some(_), _) => Timer::HighResolution,
                (None, Some(_)) => Timer::Millisecond,
                (None, None) => Timer::Coarse,
            };
            let shared = std::sync::Arc::new(win::Shared::new(event, kind));
            Self {
                waker: Waker { thread, shared },
                timer,
                steps,
            }
        }
        #[cfg(not(windows))]
        Self {
            waker: Waker { thread },
        }
    }

    /// For the threads that wake this one.
    pub fn waker(&self) -> Waker {
        self.waker.clone()
    }

    /// Waits for `up_to`, or until woken. May end sooner: the caller looks again.
    pub fn wait(&mut self, up_to: Duration) {
        #[cfg(windows)]
        if let Some(timer) = &self.timer {
            if self.waker.shared.wait(timer, up_to) {
                return;
            }
            // Parked from here on.
            self.timer = None;
            self.steps = win::ShortSteps::ask();
            self.waker.shared.now(match self.steps {
                Some(_) => Timer::Millisecond,
                None => Timer::Coarse,
            });
            return;
        }
        std::thread::park_timeout(up_to);
    }
}

#[cfg(windows)]
mod win {
    use super::Timer;
    use core::ffi::c_void;
    use std::sync::atomic::{AtomicU8, Ordering};
    use std::time::Duration;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::Threading::{CreateEventW, GetCurrentProcess, SetEvent};

    /// `CREATE_WAITABLE_TIMER_HIGH_RESOLUTION`.
    const HIGH_RESOLUTION: u32 = 0x0000_0002;
    /// `TIMER_MODIFY_STATE` and `SYNCHRONIZE`: to set the timer and to wait for it.
    const SET_AND_WAIT: u32 = 0x0002 | 0x0010_0000;
    /// How long past its time the timer is waited for before it counts as failed, in ms: a
    /// timer that never fires must not stop a sound thread.
    const FAILED_AFTER_MS: u32 = 100;
    /// `ProcessPowerThrottling`, of `PROCESS_INFORMATION_CLASS`.
    const POWER_THROTTLING: i32 = 4;
    /// `PROCESS_POWER_THROTTLING_CURRENT_VERSION`.
    const THROTTLING_VERSION: u32 = 1;
    /// `PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION`.
    const IGNORE_TIMER_RESOLUTION: u32 = 0x4;

    /// `PROCESS_POWER_THROTTLING_STATE`.
    #[repr(C)]
    struct Throttling {
        version: u32,
        control: u32,
        state: u32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateWaitableTimerExW(
            attributes: *const c_void,
            name: *const u16,
            flags: u32,
            access: u32,
        ) -> HANDLE;
        fn SetWaitableTimer(
            timer: HANDLE,
            due: *const i64,
            period: i32,
            routine: *const c_void,
            argument: *const c_void,
            resume: i32,
        ) -> i32;
        fn WaitForMultipleObjects(count: u32, handles: *const HANDLE, all: i32, ms: u32) -> u32;
        fn GetProcessInformation(
            process: HANDLE,
            class: i32,
            information: *mut c_void,
            size: u32,
        ) -> i32;
        fn SetProcessInformation(
            process: HANDLE,
            class: i32,
            information: *const c_void,
            size: u32,
        ) -> i32;
    }

    #[link(name = "winmm")]
    unsafe extern "system" {
        fn timeBeginPeriod(ms: u32) -> u32;
        fn timeEndPeriod(ms: u32) -> u32;
    }

    /// An event or a timer of this value's own.
    pub(super) struct Handle(HANDLE);

    // SAFETY: a kernel object's handle, used by any thread; closed once, when dropped.
    unsafe impl Send for Handle {}
    // SAFETY: as above; every call on it is safe from several threads at once.
    unsafe impl Sync for Handle {}

    impl Handle {
        /// An event that is unset again by the wait it ends.
        pub(super) fn event() -> Option<Self> {
            // SAFETY: no attributes and no name; automatic reset, not set at first.
            let h = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
            if h.is_null() {
                return None;
            }
            Some(Self(h))
        }

        /// A high-resolution timer, unset again by the wait it ends.
        pub(super) fn timer() -> Option<Self> {
            // SAFETY: no attributes and no name; documented flags and rights.
            let h = unsafe {
                CreateWaitableTimerExW(
                    std::ptr::null(),
                    std::ptr::null(),
                    HIGH_RESOLUTION,
                    SET_AND_WAIT,
                )
            };
            if h.is_null() {
                return None;
            }
            Some(Self(h))
        }
    }

    impl Drop for Handle {
        fn drop(&mut self) {
            // SAFETY: this value's own handle, closed once, here.
            unsafe { CloseHandle(self.0) };
        }
    }

    /// What the waiting thread and those that wake it share.
    pub(super) struct Shared {
        event: Option<Handle>,
        /// The [`Timer`], as its number.
        timer: AtomicU8,
    }

    impl Shared {
        pub(super) fn new(event: Option<Handle>, timer: Timer) -> Self {
            Self {
                event,
                timer: AtomicU8::new(timer as u8),
            }
        }

        pub(super) fn now(&self, timer: Timer) {
            self.timer.store(timer as u8, Ordering::Relaxed);
        }

        pub(super) fn timer(&self) -> Timer {
            let n = self.timer.load(Ordering::Relaxed);
            [Timer::HighResolution, Timer::Millisecond]
                .into_iter()
                .find(|t| *t as u8 == n)
                .unwrap_or(Timer::Coarse)
        }

        pub(super) fn set_event(&self) {
            if let Some(event) = &self.event {
                // SAFETY: an event of this value's own, open as long as it is.
                unsafe { SetEvent(event.0) };
            }
        }

        /// Waits for `timer`, set to `up_to` from now, or for the event. Whether one of them
        /// ended it: otherwise the timer is of no use.
        pub(super) fn wait(&self, timer: &Handle, up_to: Duration) -> bool {
            let Some(event) = &self.event else {
                return false;
            };
            // In steps of 100 ns, below 0 for a time from now; rounded up, never to 0.
            let steps = up_to.as_nanos().div_ceil(100).max(1);
            let due = -i64::try_from(steps).unwrap_or(i64::MAX);
            let ms = u32::try_from(up_to.as_millis())
                .unwrap_or(u32::MAX)
                .min(u32::MAX / 2);
            let both = [event.0, timer.0];
            // SAFETY: two handles that are open for the calls, in an array of that length; a
            // time of our own; no routine to call.
            unsafe {
                SetWaitableTimer(timer.0, &due, 0, std::ptr::null(), std::ptr::null(), 0) != 0
                    // (`WAIT_OBJECT_0` is 0: the number of the one that ended the wait. More:
                    // the limit passed, or an error.)
                    && WaitForMultipleObjects(2, both.as_ptr(), 0, ms + FAILED_AFTER_MS) < 2
            }
        }
    }

    /// The system's timer in steps of 1 ms for this process, as long as this is kept.
    pub(super) struct ShortSteps(());

    impl ShortSteps {
        pub(super) fn ask() -> Option<Self> {
            // SAFETY: a plain call; given back when dropped.
            if unsafe { timeBeginPeriod(1) } != 0 {
                return None;
            }
            Some(Self(()))
        }
    }

    impl Drop for ShortSteps {
        fn drop(&mut self) {
            // SAFETY: a plain call, once for the ask that made this value.
            unsafe { timeEndPeriod(1) };
        }
    }

    /// Asks Windows 11 to keep to the process's fine timers while its windows are out of
    /// sight and it plays nothing: it may go back to long steps then. What else the program
    /// set there stays. Refused by an older Windows, which doesn't do that.
    pub(super) fn keep_timers_fine() {
        let size = std::mem::size_of::<Throttling>() as u32;
        let mut t = Throttling {
            version: THROTTLING_VERSION,
            control: 0,
            state: 0,
        };
        // SAFETY: the current process's pseudo-handle; a structure of our own as documented,
        // with its size, alive for the calls.
        unsafe {
            let process = GetCurrentProcess();
            if GetProcessInformation(process, POWER_THROTTLING, (&raw mut t).cast(), size) == 0 {
                (t.control, t.state) = (0, 0);
            }
            t.version = THROTTLING_VERSION;
            // (Controlled by the process, and off.)
            t.control |= IGNORE_TIMER_RESOLUTION;
            t.state &= !IGNORE_TIMER_RESOLUTION;
            SetProcessInformation(process, POWER_THROTTLING, (&raw const t).cast(), size);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    /// Woken by another thread, long before its time.
    fn is_woken(mut wait: FineWait) {
        let waker = wait.waker();
        let began = Instant::now();
        let other = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            waker.wake();
        });
        while began.elapsed() < Duration::from_millis(20) {
            wait.wait(Duration::from_secs(30));
        }
        assert!(began.elapsed() < Duration::from_secs(20));
        other.join().unwrap();
    }

    #[test]
    fn a_wait_ends_when_its_thread_is_woken() {
        is_woken(FineWait::here());
    }

    /// A wake that comes before the wait isn't lost.
    #[test]
    fn a_wake_before_the_wait_ends_it() {
        let mut wait = FineWait::here();
        wait.waker().wake();
        let began = Instant::now();
        wait.wait(Duration::from_secs(30));
        assert!(began.elapsed() < Duration::from_secs(20));
    }

    #[test]
    fn a_wait_ends_when_its_time_is_past() {
        let mut wait = FineWait::here();
        let (began, time) = (Instant::now(), Duration::from_millis(5));
        while let Some(left) = time.checked_sub(began.elapsed()).filter(|d| !d.is_zero()) {
            wait.wait(left);
        }
        assert!(began.elapsed() < Duration::from_secs(20));
        assert_eq!(wait.waker().timer() == Timer::System, cfg!(not(windows)));
    }

    /// Without the high-resolution timer the thread is parked, and woken all the same.
    #[cfg(windows)]
    #[test]
    fn a_wait_without_the_fine_timer_is_woken_too() {
        let mut wait = FineWait::here();
        wait.timer = None;
        is_woken(wait);
    }
}
