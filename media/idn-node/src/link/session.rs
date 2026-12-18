//! The per-user helper's two roles started by the Node's service on Windows
//! (idn-node.md §N.12.2, §N.48): `idn-session` runs in each person's desktop session.
//! A service lives in session 0 and can neither show anything to the person nor capture or
//! drive their screen, so it starts the helper there:
//!
//! - The session agent (`idn-session`, [`HelperSupervisor::start_agents`]): one per
//!   logged-on session, as that session's user (never SYSTEM): the session's services,
//!   lists and notices. Started again when it ends; ended when its user logs off.
//! - The desktop worker (`idn-session --desktop`, [`HelperSupervisor::start_desktop`])
//!   for remote support: one, in the active console session on whichever desktop has the
//!   input: the user's token on their desktop, winlogon's (SYSTEM) at the login screen and
//!   on the secure desktop. Started again on the new desktop whenever the input desktop switches (the
//!   worker sees the switch and ends with [`EXIT_TO_DEFAULT`] or [`EXIT_TO_WINLOGON`]).
//!   Each launch gets a new one-time secret in its environment
//!   ([`crate::link::worker::SECRET_ENV`]), noted with its process id in the
//!   [`crate::link::worker::Launches`] the local API checks the worker against.
//!
//! A [`HelperSupervisor`] keeps one role running until it is stopped. The building blocks
//! ([`active_console_session`], [`input_desktop_name`], [`launch_in_session_with`],
//! [`attach_to_input_desktop`]) are public.
//!
//! Off Windows the supervisor is a no-op: the agent is started in the user's session by
//! the desktop's autostart (or a systemd user unit), and there it runs the desktop worker
//! too. On Windows without the service (a Node a program hosts, a user's Node) nothing is
//! launched: that Node runs in the person's session and asks and shows notices itself.

#[cfg(windows)]
pub use imp::*;

#[cfg(not(windows))]
mod stub {
    /// A no-op on non-Windows: nothing to do, so starting one does nothing.
    pub struct HelperSupervisor;

    impl HelperSupervisor {
        /// Does nothing off Windows.
        pub fn start_agents(_cmdline: String, _env: Vec<(String, String)>) -> HelperSupervisor {
            HelperSupervisor
        }
        /// Does nothing off Windows.
        pub fn start_desktop(
            _cmdline: String,
            _env: Vec<(String, String)>,
            _launches: std::sync::Arc<crate::link::worker::Launches>,
        ) -> HelperSupervisor {
            HelperSupervisor
        }
        /// Does nothing off Windows.
        pub fn stop(self) {}
    }
}

#[cfg(not(windows))]
pub use stub::*;

#[cfg(windows)]
mod imp {
    use std::io;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, WAIT_TIMEOUT};
    use windows_sys::Win32::Security::{
        DuplicateTokenEx, SecurityImpersonation, TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE,
        TOKEN_QUERY, TokenPrimary,
    };
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::RemoteDesktop::{
        ProcessIdToSessionId, WTS_CURRENT_SERVER_HANDLE, WTS_SESSION_INFOW, WTSEnumerateSessionsW,
        WTSFreeMemory, WTSGetActiveConsoleSessionId, WTSQueryUserToken,
    };
    use windows_sys::Win32::System::StationsAndDesktops::{
        CloseDesktop, GetUserObjectInformationW, OpenInputDesktop, SetThreadDesktop, UOI_NAME,
    };
    use windows_sys::Win32::System::Threading::{
        CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW, OpenProcess,
        OpenProcessToken, PROCESS_INFORMATION, PROCESS_QUERY_INFORMATION, STARTUPINFOW,
        TerminateProcess, WaitForSingleObject,
    };

    fn last_error() -> io::Error {
        // SAFETY: no arguments.
        io::Error::from_raw_os_error(unsafe { GetLastError() } as i32)
    }

    use idn_common::win::wide;

    /// A closed-on-drop Windows handle.
    struct Handle(HANDLE);
    impl Drop for Handle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: a handle we own, closed once, here.
                unsafe { CloseHandle(self.0) };
            }
        }
    }

    /// The active console session, or `None` when no one is at the physical console
    /// (`0xFFFFFFFF`).
    pub fn active_console_session() -> Option<u32> {
        // SAFETY: no arguments.
        let s = unsafe { WTSGetActiveConsoleSessionId() };
        (s != 0xFFFF_FFFF).then_some(s)
    }

    /// The name of the desktop receiving input now — `Default` for the normal desktop,
    /// `Winlogon` on the secure desktop (the login screen, UAC, Ctrl+Alt+Del).
    pub fn input_desktop_name() -> Option<String> {
        // SAFETY: the desktop handle is checked, then closed here; `buf` holds the byte count
        // given.
        unsafe {
            // 0x0001 = DESKTOP_READOBJECTS: enough to read the name.
            let d = OpenInputDesktop(0, 0, 0x0001);
            if d.is_null() {
                return None;
            }
            let mut buf = [0u16; 256];
            let mut len = 0u32;
            let ok = GetUserObjectInformationW(
                d as HANDLE,
                UOI_NAME,
                buf.as_mut_ptr() as *mut _,
                (buf.len() * 2) as u32,
                &mut len,
            );
            CloseDesktop(d);
            if ok == 0 {
                return None;
            }
            let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            Some(String::from_utf16_lossy(&buf[..n]))
        }
    }

    /// Makes the current thread's desktop the input desktop — a helper calls this so its
    /// windows and input land where the user is looking. Call it again after a switch.
    pub fn attach_to_input_desktop() -> io::Result<()> {
        // SAFETY: the desktop handle is checked before use; it is left open as the thread's
        // desktop.
        unsafe {
            // GENERIC_ALL so a helper can both read and write (draw, inject).
            let d = OpenInputDesktop(0, 1, 0x1000_0000);
            if d.is_null() {
                return Err(last_error());
            }
            if SetThreadDesktop(d) == 0 {
                let e = last_error();
                CloseDesktop(d);
                return Err(e);
            }
            // The desktop stays current for the thread; the handle can close.
            Ok(())
        }
    }

    /// A token good for `session`: the logged-in user's if someone is logged in, else
    /// `winlogon`'s (SYSTEM, so the helper can reach the secure desktop and login screen).
    fn session_token(session: u32) -> io::Result<Handle> {
        let mut tok: HANDLE = std::ptr::null_mut();
        // SAFETY: `tok` is ours to fill.
        if unsafe { WTSQueryUserToken(session, &mut tok) } != 0 {
            return Ok(Handle(tok));
        }
        winlogon_token(session)
    }

    /// A primary token duplicated from `winlogon.exe` in `session` (SYSTEM).
    fn winlogon_token(session: u32) -> io::Result<Handle> {
        let pid = find_process("winlogon.exe", session)
            .ok_or_else(|| io::Error::other("no winlogon in the session"))?;
        // SAFETY: each handle is checked before use and owned by a `Handle` after; out-params of
        // our own.
        unsafe {
            let proc = OpenProcess(PROCESS_QUERY_INFORMATION, 0, pid);
            if proc.is_null() {
                return Err(last_error());
            }
            let proc = Handle(proc);
            let mut tok: HANDLE = std::ptr::null_mut();
            if OpenProcessToken(
                proc.0,
                TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_ASSIGN_PRIMARY,
                &mut tok,
            ) == 0
            {
                return Err(last_error());
            }
            let tok = Handle(tok);
            let mut dup: HANDLE = std::ptr::null_mut();
            if DuplicateTokenEx(
                tok.0,
                0,
                std::ptr::null(),
                SecurityImpersonation,
                TokenPrimary,
                &mut dup,
            ) == 0
            {
                return Err(last_error());
            }
            Ok(Handle(dup))
        }
    }

    /// The id of a process named `name` (case-insensitive) in `session`, if any.
    fn find_process(name: &str, session: u32) -> Option<u32> {
        // SAFETY: the snapshot handle is checked and owned by `snap`; `e` has its dwSize set, as
        // Process32FirstW/NextW require.
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snap.is_null() {
                return None;
            }
            let snap = Handle(snap);
            let mut e: PROCESSENTRY32W = std::mem::zeroed();
            e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
            let mut ok = Process32FirstW(snap.0, &mut e);
            while ok != 0 {
                let n = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(0);
                let exe = String::from_utf16_lossy(&e.szExeFile[..n]);
                if exe.eq_ignore_ascii_case(name) {
                    let mut sid = 0u32;
                    if ProcessIdToSessionId(e.th32ProcessID, &mut sid) != 0 && sid == session {
                        return Some(e.th32ProcessID);
                    }
                }
                ok = Process32NextW(snap.0, &mut e);
            }
            None
        }
    }

    /// A launched helper process; killed and closed on drop.
    pub struct Child {
        process: HANDLE,
        thread: HANDLE,
        pid: u32,
    }

    // SAFETY: the handles are owned and only used here; Windows handles are movable.
    unsafe impl Send for Child {}

    impl Child {
        /// Its process id.
        pub fn pid(&self) -> u32 {
            self.pid
        }
        /// Whether it is still running.
        pub fn running(&self) -> bool {
            // SAFETY: `process` is ours until `Drop`.
            unsafe { WaitForSingleObject(self.process, 0) == WAIT_TIMEOUT }
        }
        /// Its exit code once it has ended (`None` while it runs).
        pub fn exit_code(&self) -> Option<u32> {
            if self.running() {
                return None;
            }
            let mut c = 0u32;
            // SAFETY: `process` is ours until `Drop`; `c` is ours to fill.
            (unsafe {
                windows_sys::Win32::System::Threading::GetExitCodeProcess(self.process, &mut c)
            } != 0)
                .then_some(c)
        }
        /// Ends it.
        pub fn kill(&self) {
            // SAFETY: `process` is ours until `Drop`.
            unsafe {
                TerminateProcess(self.process, 1);
            }
        }
    }

    impl Drop for Child {
        fn drop(&mut self) {
            self.kill();
            // SAFETY: both handles ours, closed once, here.
            unsafe {
                CloseHandle(self.thread);
                CloseHandle(self.process);
            }
        }
    }

    /// Starts `cmdline` in `session` on `desktop` (a name like `Default` or `Winlogon`,
    /// under `winsta0`), as the session's user or SYSTEM, with `env` added to (or replacing
    /// in) the environment the process gets (a secret for it alone: nothing on its command
    /// line, which every user may read). The service must hold `SE_INCREASE_QUOTA` and
    /// `SE_ASSIGNPRIMARYTOKEN` (a LocalSystem service does).
    pub fn launch_in_session_with(
        session: u32,
        cmdline: &str,
        desktop: &str,
        env: &[(&str, &str)],
    ) -> io::Result<Child> {
        launch_with(session_token(session)?, cmdline, desktop, env)
    }

    /// Starts `cmdline` in `session` on its `Default` desktop as the session's user only
    /// (never SYSTEM), with `env` added to (or replacing in) the environment it gets: an
    /// error when nobody is logged on there.
    pub fn launch_as_user(session: u32, cmdline: &str, env: &[(&str, &str)]) -> io::Result<Child> {
        let mut tok: HANDLE = std::ptr::null_mut();
        // SAFETY: `tok` is ours to fill.
        if unsafe { WTSQueryUserToken(session, &mut tok) } == 0 {
            return Err(last_error());
        }
        launch_with(Handle(tok), cmdline, "Default", env)
    }

    /// The environment block `user` would get (its profile's; the service's when there is
    /// none), with `extra` set in it: `None` with no `extra` and no profile (the service's
    /// own, as CreateProcessAsUserW gives it then).
    fn environment(user: &Handle, extra: &[(&str, &str)]) -> Option<Vec<u16>> {
        use windows_sys::Win32::System::Environment::{
            CreateEnvironmentBlock, DestroyEnvironmentBlock,
        };
        let mut vars: Vec<Vec<u16>> = Vec::new();
        let mut env: *mut core::ffi::c_void = std::ptr::null_mut();
        // SAFETY: `user.0` is a live token; the block CreateEnvironmentBlock gives is a
        // run of NUL-terminated strings ended by an empty one, read up to there, then
        // freed once.
        unsafe {
            if CreateEnvironmentBlock(&mut env, user.0, 0) != 0 && !env.is_null() {
                let mut p = env as *const u16;
                loop {
                    let mut n = 0usize;
                    while *p.add(n) != 0 {
                        n += 1;
                    }
                    if n == 0 {
                        break;
                    }
                    vars.push(std::slice::from_raw_parts(p, n).to_vec());
                    p = p.add(n + 1);
                }
                DestroyEnvironmentBlock(env);
            } else if extra.is_empty() {
                return None;
            } else {
                use std::os::windows::ffi::OsStrExt;
                for (k, v) in std::env::vars_os() {
                    let mut e: Vec<u16> = k.encode_wide().collect();
                    e.push(u16::from(b'='));
                    e.extend(v.encode_wide());
                    vars.push(e);
                }
            }
        }
        for (k, v) in extra {
            let prefix: Vec<u16> = format!("{k}=").encode_utf16().collect();
            vars.retain(|e| {
                !(e.len() >= prefix.len()
                    && String::from_utf16_lossy(&e[..prefix.len()])
                        .eq_ignore_ascii_case(&format!("{k}=")))
            });
            vars.push(format!("{k}={v}").encode_utf16().collect());
        }
        let mut block = Vec::new();
        for e in vars {
            block.extend(e);
            block.push(0);
        }
        block.push(0);
        Some(block)
    }

    fn launch_with(
        token: Handle,
        cmdline: &str,
        desktop: &str,
        extra_env: &[(&str, &str)],
    ) -> io::Result<Child> {
        let mut cmd = wide(cmdline);
        let mut desk = wide(&format!("winsta0\\{desktop}"));
        // The user's own environment (their profile, TEMP, APPDATA): with the service's,
        // the helper wrote into SYSTEM's profile. None to be had (no profile loaded): the
        // service's.
        let env = environment(&token, extra_env);
        // SAFETY: `token` is a live primary token; `cmd` and `desk` are NUL-terminated and
        // writable, alive through the call; `env`, when there, is a run of NUL-terminated
        // UTF-16 strings ended by an empty one, alive through the call; `si` and `pi` are
        // ours.
        unsafe {
            let mut si: STARTUPINFOW = std::mem::zeroed();
            si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
            si.lpDesktop = desk.as_mut_ptr();
            let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
            let env_ptr: *const core::ffi::c_void = match &env {
                Some(b) => b.as_ptr().cast::<core::ffi::c_void>(),
                None => std::ptr::null(),
            };
            let ok = CreateProcessAsUserW(
                token.0,
                std::ptr::null(),
                cmd.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                // (No console window: one stood on the station's screen, closing it
                // killed the helper and it came back.)
                CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW,
                env_ptr,
                std::ptr::null(),
                &si,
                &mut pi,
            );
            if ok == 0 {
                return Err(last_error());
            }
            Ok(Child {
                process: pi.hProcess,
                thread: pi.hThread,
                pid: pi.dwProcessId,
            })
        }
    }

    /// Keeps one of the helper's roles running (the session agents or the desktop worker).
    /// Start it once; it runs a background thread that starts the helper again when it ends, or (the desktop
    /// worker) when the console session or the input desktop changes, until
    /// [`HelperSupervisor::stop`].
    pub struct HelperSupervisor {
        stop: Arc<AtomicBool>,
        join: Option<std::thread::JoinHandle<()>>,
    }

    impl HelperSupervisor {
        /// Starts supervising the session agents `cmdline`: one per session someone is
        /// logged on in, `env` added to the environment each gets.
        pub fn start_agents(cmdline: String, env: Vec<(String, String)>) -> HelperSupervisor {
            let stop = Arc::new(AtomicBool::new(false));
            let s = stop.clone();
            let join = std::thread::Builder::new()
                .name("idn-session-agents".into())
                .spawn(move || supervise_agents(&s, &cmdline, &env))
                .ok();
            HelperSupervisor { stop, join }
        }

        /// Starts supervising the desktop worker `cmdline`, each launch with `env` and a
        /// new one-time secret in its environment ([`crate::link::worker::SECRET_ENV`]),
        /// noted with its process id in `launches`.
        pub fn start_desktop(
            cmdline: String,
            env: Vec<(String, String)>,
            launches: Arc<crate::link::worker::Launches>,
        ) -> HelperSupervisor {
            let stop = Arc::new(AtomicBool::new(false));
            let s = stop.clone();
            let join = std::thread::Builder::new()
                .name("idn-session-desktop".into())
                .spawn(move || {
                    supervise_desktop(&s, &cmdline, &env, &launches);
                    launches.clear();
                })
                .ok();
            HelperSupervisor { stop, join }
        }

        /// Stops supervising; the helpers it started end.
        pub fn stop(mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(j) = self.join.take() {
                let _ = j.join();
            }
        }
    }

    impl Drop for HelperSupervisor {
        /// Stops the supervising thread and waits for it, so the helper is ended (its
        /// `Child` dropped) before the service's process exits: without the wait the
        /// process ended first and the helper outlived the service, holding its program
        /// (the installer stopped it until now).
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(j) = self.join.take() {
                let _ = j.join();
            }
        }
    }

    /// The exit codes a helper ends with when the session's input desktop changed under it
    /// (it can see that; this service, in session 0, can't): the desktop to start the next
    /// one on (the supervisor never followed the login screen, UAC or a lock).
    pub const EXIT_TO_DEFAULT: u32 = 20;
    pub const EXIT_TO_WINLOGON: u32 = 21;

    /// Whether a user is logged on in `session` (its token can be had).
    pub fn user_logged_on(session: u32) -> bool {
        let mut tok: HANDLE = std::ptr::null_mut();
        // SAFETY: `tok` is ours to fill, closed below when given.
        let ok = unsafe { WTSQueryUserToken(session, &mut tok) } != 0;
        if ok {
            // SAFETY: a handle just given.
            unsafe { windows_sys::Win32::Foundation::CloseHandle(tok) };
        }
        ok
    }

    /// A helper that ran at least this long before it ended is started again after the
    /// shortest wait.
    const RAN_LONG: Duration = Duration::from_secs(30);

    /// When a helper that ended by itself (or wouldn't start) may start again: after a
    /// wait that grows while it keeps ending soon, 1 s up to a minute, the shortest again
    /// once one ran [`RAN_LONG`].
    struct Restarts {
        started: Instant,
        waits: idn_common::backoff::Backoff,
        not_before: Option<Instant>,
    }

    impl Restarts {
        fn new() -> Restarts {
            Restarts {
                started: Instant::now(),
                waits: idn_common::backoff::Backoff::new(
                    Duration::from_secs(1),
                    Duration::from_secs(60),
                ),
                not_before: None,
            }
        }

        /// One started now.
        fn started(&mut self) {
            self.started = Instant::now();
            self.not_before = None;
        }

        /// The one started last ended by itself: how long it ran, and the wait before the
        /// next (from now).
        fn ended(&mut self) -> (Duration, Duration) {
            let ran = self.left();
            (ran, self.failed())
        }

        /// The one started last was ended (it moved, or ended by itself): how long it ran.
        /// No wait from this alone.
        fn left(&mut self) -> Duration {
            let ran = self.started.elapsed();
            if ran >= RAN_LONG {
                self.waits.reset();
            }
            ran
        }

        /// A start failed: the wait before the next (from now).
        fn failed(&mut self) -> Duration {
            let wait = self.waits.next();
            self.not_before = Some(Instant::now() + wait);
            wait
        }

        /// The wait isn't over.
        fn waiting(&self) -> bool {
            self.not_before.is_some_and(|t| Instant::now() < t)
        }
    }

    /// The sessions someone is logged on in (session 0, the services', left out).
    fn user_sessions() -> Vec<u32> {
        let mut info: *mut WTS_SESSION_INFOW = std::ptr::null_mut();
        let mut count = 0u32;
        // SAFETY: out-params of our own; the list the call allocates is read for `count`
        // entries, then freed with WTSFreeMemory.
        let ids: Vec<u32> = unsafe {
            if WTSEnumerateSessionsW(WTS_CURRENT_SERVER_HANDLE, 0, 1, &mut info, &mut count) == 0
                || info.is_null()
            {
                return Vec::new();
            }
            let ids = std::slice::from_raw_parts(info, count as usize)
                .iter()
                .map(|s| s.SessionId)
                .collect();
            WTSFreeMemory(info as *mut _);
            ids
        };
        ids.into_iter()
            .filter(|&s| s != 0 && user_logged_on(s))
            .collect()
    }

    /// The session agents: one per session someone is logged on in, as that user, started
    /// again (after a growing wait while it keeps ending soon) when it ends, ended when its
    /// user logs off. One agent a session is the agent's own rule too (its named mutex).
    fn supervise_agents(stop: &AtomicBool, cmdline: &str, env: &[(String, String)]) {
        use std::collections::HashMap;
        let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        struct Slot {
            child: Option<Child>,
            restarts: Restarts,
        }
        let mut agents: HashMap<u32, Slot> = HashMap::new();
        while !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_secs(2));
            let sessions = user_sessions();
            // Logged off: its agent ends (dropping it kills one still running).
            agents.retain(|s, _| sessions.contains(s));
            for session in sessions {
                let slot = agents.entry(session).or_insert_with(|| Slot {
                    child: None,
                    restarts: Restarts::new(),
                });
                if slot.child.as_ref().is_some_and(Child::running) {
                    continue;
                }
                if let Some(c) = slot.child.take() {
                    let (ran, wait) = slot.restarts.ended();
                    idn_open_protocol::log::log(&format!(
                        "session agent (session {session}): ended (exit code {}) after {} s; started again in {} s",
                        c.exit_code()
                            .map_or("unknown".to_owned(), |c| c.to_string()),
                        ran.as_secs(),
                        wait.as_secs()
                    ));
                }
                if slot.restarts.waiting() {
                    continue;
                }
                match launch_as_user(session, cmdline, &env) {
                    Ok(c) => {
                        slot.child = Some(c);
                        slot.restarts.started();
                    }
                    Err(e) => {
                        let wait = slot.restarts.failed();
                        idn_open_protocol::log::log(&format!(
                            "session agent: couldn't start in session {session}: {e}; trying again in {} s",
                            wait.as_secs()
                        ));
                    }
                }
            }
        }
    }

    /// The desktop worker: one, in the active console session on the desktop that has the
    /// input, each launch with a new one-time secret noted in `launches`.
    fn supervise_desktop(
        stop: &AtomicBool,
        cmdline: &str,
        env: &[(String, String)],
        launches: &crate::link::worker::Launches,
    ) {
        // (session, desktop, launched with a user's token, the helper)
        let mut current: Option<(u32, String, bool, Child)> = None;
        let mut desktop = String::from("Default");
        // A helper that ends by itself (or won't start) is started again after a wait
        // (`Restarts`). The wait holds for the same session, desktop and user (`wait_at`);
        // any change starts one at once.
        let mut restarts = Restarts::new();
        let mut wait_at: Option<(u32, String, bool)> = None;
        while !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_secs(1));
            let Some(session) = active_console_session() else {
                current = None; // dropping it kills the helper
                continue;
            };
            // The desktop as the last helper said when it left (its exit code), or as
            // this service can tell (rarely: it sees session 0's).
            if let Some((_, _, _, c)) = &current {
                match c.exit_code() {
                    Some(EXIT_TO_WINLOGON) => desktop = "Winlogon".into(),
                    Some(EXIT_TO_DEFAULT) => desktop = "Default".into(),
                    _ => {}
                }
            }
            if let Some(d) = input_desktop_name() {
                desktop = d;
            }
            let user = user_logged_on(session);
            // Again when a user logs on: a helper started with SYSTEM's token for the
            // login screen went on in the user's session.
            let restart = match &current {
                Some((s, d, u, c)) => *s != session || *d != desktop || *u != user || !c.running(),
                None => true,
            };
            if restart {
                let here = (session, desktop.clone(), user);
                match &current {
                    // Ended by itself, where it was started.
                    Some((s, d, u, c))
                        if (*s, d.as_str(), *u) == (session, desktop.as_str(), user) =>
                    {
                        let (ran, wait) = restarts.ended();
                        idn_open_protocol::log::log(&format!(
                            "desktop worker: ended (exit code {}) after {} s; started again in {} s",
                            c.exit_code()
                                .map_or("unknown".to_owned(), |c| c.to_string()),
                            ran.as_secs(),
                            wait.as_secs()
                        ));
                        wait_at = Some(here.clone());
                    }
                    Some(_) => {
                        restarts.left();
                    }
                    None => {}
                }
                current = None;
                if wait_at.as_ref() == Some(&here) && restarts.waiting() {
                    continue;
                }
                wait_at = None;
                let secret = crate::link::worker::Launches::new_secret();
                let launched = {
                    let mut with: Vec<(&str, &str)> =
                        env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
                    with.push((crate::link::worker::SECRET_ENV, secret.as_str()));
                    launch_in_session_with(session, cmdline, &desktop, &with)
                };
                match launched {
                    Ok(child) => {
                        launches.set(secret, child.pid());
                        current = Some((session, desktop.clone(), user, child));
                        restarts.started();
                    }
                    Err(e) => {
                        // A failing launch waits too, so that it doesn't spin.
                        let wait = restarts.failed();
                        idn_open_protocol::log::log(&format!(
                            "desktop worker: couldn't start on {desktop} (session {session}): {e}; trying again in {} s",
                            wait.as_secs()
                        ));
                        wait_at = Some(here);
                    }
                }
            }
        }
    }
}
