//! The notice on the machine's screen while a remote-support session lasts (idn-node.md
//! §N.48.3): "Remote support: NAME is viewing (controlling) this screen".
//!
//! - Windows: a bar at the top of the screen, always on top, on a thread of its own with
//!   its own message loop (a plain Win32 window that takes no focus), taken off when the
//!   [`Banner`] is dropped.
//! - Linux: a desktop notification at the start and at the end (`notify-send`, else
//!   `zenity --notification`), and a log line.
//! - Elsewhere: the log line.

/// The notice's text for `user` viewing (or `control`ling) the screen.
pub fn text(user: &str, control: bool) -> String {
    format!(
        "Remote support: {} is {} this screen",
        clean(user),
        if control { "controlling" } else { "viewing" }
    )
}

/// A name as shown: no control characters, at most 64 characters, `someone` when empty.
fn clean(user: &str) -> String {
    let u: String = user.chars().filter(|c| !c.is_control()).take(64).collect();
    if u.trim().is_empty() {
        "someone".into()
    } else {
        u
    }
}

/// The notice for one session, shown while this lives.
pub struct Banner {
    /// What it says (for its end).
    text: String,
    /// The bar on the screen, closed when dropped.
    #[cfg(windows)]
    _window: imp::Window,
}

impl Banner {
    /// Shows the notice that `user` views (or `control`s) this screen.
    pub fn show(user: &str, control: bool) -> Banner {
        let text = text(user, control);
        idn_open_protocol::log::log(&format!("remote: notice shown: {text}"));
        #[cfg(target_os = "linux")]
        linux::notify(&text);
        Banner {
            #[cfg(windows)]
            _window: imp::Window::open(&text),
            text,
        }
    }
}

impl Drop for Banner {
    fn drop(&mut self) {
        idn_open_protocol::log::log(&format!("remote: notice taken off (ended): {}", self.text));
        #[cfg(target_os = "linux")]
        linux::notify(&format!(
            "Ended. {}",
            self.text.replacen(" is ", " was ", 1)
        ));
    }
}

#[cfg(target_os = "linux")]
mod linux {
    /// The text with `&`, `<` and `>` as entities: notification servers read markup in a
    /// notification's body, and a name must show as typed.
    fn escaped(t: &str) -> String {
        t.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    }

    /// A desktop notification in the user's session (no wait for it): `notify-send`,
    /// else (missing, or no notification service to take it) zenity's. The notice is in
    /// the log too, whether or not a desktop showed it.
    pub(super) fn notify(text: &str) {
        use idn_common::cmd::RunWithin as _;
        idn_open_protocol::log::log(&format!("remote: notice: {text}"));
        let body = escaped(text);
        let _ = std::thread::Builder::new()
            .name("idn-notice".into())
            .spawn(move || {
                let quiet = |c: &mut std::process::Command| {
                    c.stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null());
                };
                let mut c = std::process::Command::new("notify-send");
                c.args(["-a", "IDN", "-u", "critical", "IDN remote support", &body]);
                quiet(&mut c);
                // (notify-send ends at once: with an error when nothing takes it. One that
                // hangs is given up.)
                let limit = std::time::Duration::from_secs(10);
                if c.status_within(limit).is_ok_and(|s| s.success()) {
                    return;
                }
                let mut c = std::process::Command::new("zenity");
                c.args(["--notification", &format!("--text={body}")]);
                quiet(&mut c);
                // (It may stay for as long as it is shown: no limit, but it ends with the
                // Node.)
                match idn_common::supervisor::spawn_owned(&mut c) {
                    Ok(mut shown) => drop(shown.wait()),
                    Err(_) => idn_open_protocol::log::log(
                        "remote: no desktop notification could be shown (notify-send and \
                         zenity missing or refused): the notice is in the log only",
                    ),
                }
            });
    }
}

#[cfg(windows)]
mod imp {
    use idn_common::sync::LockOk as _;
    use idn_common::win::wide;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::{
        BeginPaint, CreateSolidBrush, DT_CENTER, DT_SINGLELINE, DT_VCENTER, DeleteObject,
        DrawTextW, EndPaint, FillRect, PAINTSTRUCT, SetBkMode, SetTextColor, TRANSPARENT,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CREATESTRUCTW, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
        GWLP_USERDATA, GetClientRect, GetMessageW, GetSystemMetrics, GetWindowLongPtrW,
        HWND_TOPMOST, MSG, PostMessageW, PostQuitMessage, RegisterClassW, SM_CXSCREEN,
        SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetTimer, SetWindowLongPtrW,
        SetWindowPos, ShowWindow, TranslateMessage, WM_CLOSE, WM_CREATE, WM_DESTROY, WM_PAINT,
        WM_TIMER, WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
        WS_VISIBLE,
    };

    /// The bar's height and widest width, in pixels.
    const HEIGHT: i32 = 30;
    const WIDTH: i32 = 760;
    /// How often it is put back on top of other always-on-top windows, ms.
    const ON_TOP_MS: u32 = 2000;

    /// The bar, on its own thread; closed when dropped.
    pub(super) struct Window {
        hwnd: Arc<Mutex<Option<usize>>>,
        closed: Arc<AtomicBool>,
    }

    impl Window {
        pub(super) fn open(text: &str) -> Window {
            let hwnd: Arc<Mutex<Option<usize>>> = Arc::default();
            let closed = Arc::new(AtomicBool::new(false));
            let (h, c, t) = (hwnd.clone(), closed.clone(), wide(text));
            let _ = std::thread::Builder::new()
                .name("idn-remote-banner".into())
                .spawn(move || run(t, h, c));
            Window { hwnd, closed }
        }
    }

    impl Drop for Window {
        fn drop(&mut self) {
            // (Under the lock: a window made meanwhile sees `closed` and closes itself.)
            let g = self.hwnd.lock_ok();
            self.closed.store(true, Ordering::SeqCst);
            if let Some(h) = *g {
                // SAFETY: no pointers; posting to a window gone already just fails.
                unsafe { PostMessageW(h as HWND, WM_CLOSE, 0, 0) };
            }
        }
    }

    fn run(mut text: Vec<u16>, hwnd_out: Arc<Mutex<Option<usize>>>, closed: Arc<AtomicBool>) {
        // SAFETY: a window made and run on this thread; `text` lives (on this stack) until
        // the loop ends, after the window is gone; the strings live through the calls.
        unsafe {
            let hinst = GetModuleHandleW(std::ptr::null());
            let class = wide("IdnRemoteBanner");
            let wc = WNDCLASSW {
                style: 0,
                lpfnWndProc: Some(wndproc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinst,
                hIcon: std::ptr::null_mut(),
                hCursor: std::ptr::null_mut(),
                hbrBackground: std::ptr::null_mut(),
                lpszMenuName: std::ptr::null(),
                lpszClassName: class.as_ptr(),
            };
            // (A second banner finds the class there already.)
            RegisterClassW(&wc);
            let screen = GetSystemMetrics(SM_CXSCREEN).max(320);
            let w = screen.min(WIDTH);
            let title = wide("IDN remote support");
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class.as_ptr(),
                title.as_ptr(),
                WS_POPUP | WS_VISIBLE,
                (screen - w) / 2,
                0,
                w,
                HEIGHT,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                hinst,
                (&mut text as *mut Vec<u16>).cast::<core::ffi::c_void>(),
            );
            if hwnd.is_null() {
                idn_open_protocol::log::log("remote: the notice bar couldn't be shown");
                return;
            }
            {
                let mut g = hwnd_out.lock_ok();
                if closed.load(Ordering::SeqCst) {
                    DestroyWindow(hwnd);
                    return;
                }
                *g = Some(hwnd as usize);
            }
            ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            SetTimer(hwnd, 1, ON_TOP_MS, None);
            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            *hwnd_out.lock_ok() = None;
        }
    }

    unsafe extern "system" fn wndproc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        // SAFETY: called by Windows for this class's windows: WM_CREATE's `lparam` is its
        // CREATESTRUCTW, whose create params are the text from `run`, alive until the
        // window is gone; GWLP_USERDATA holds it after (null before).
        unsafe {
            match msg {
                WM_CREATE => {
                    let cs = lparam as *const CREATESTRUCTW;
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, (*cs).lpCreateParams as isize);
                    0
                }
                WM_PAINT => {
                    let mut ps: PAINTSTRUCT = std::mem::zeroed();
                    let dc = BeginPaint(hwnd, &mut ps);
                    let mut r: RECT = std::mem::zeroed();
                    GetClientRect(hwnd, &mut r);
                    // Dark red, white text (COLORREF is 0x00BBGGRR).
                    let brush = CreateSolidBrush(0x0020_20B0);
                    FillRect(dc, &r, brush);
                    DeleteObject(brush as _);
                    SetBkMode(dc, TRANSPARENT as _);
                    SetTextColor(dc, 0x00FF_FFFF);
                    let text = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Vec<u16>;
                    if !text.is_null() {
                        DrawTextW(
                            dc,
                            (*text).as_mut_ptr(),
                            -1,
                            &mut r,
                            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                        );
                    }
                    EndPaint(hwnd, &ps);
                    0
                }
                WM_TIMER => {
                    SetWindowPos(
                        hwnd,
                        HWND_TOPMOST,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                    );
                    0
                }
                WM_CLOSE => {
                    DestroyWindow(hwnd);
                    0
                }
                WM_DESTROY => {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                    PostQuitMessage(0);
                    0
                }
                _ => DefWindowProcW(hwnd, msg, wparam, lparam),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_notice_names_who_and_how() {
        assert_eq!(
            super::text("sam", true),
            "Remote support: sam is controlling this screen"
        );
        assert_eq!(
            super::text("a\nb\u{7}", false),
            "Remote support: ab is viewing this screen"
        );
        assert_eq!(
            super::text(" ", false),
            "Remote support: someone is viewing this screen"
        );
    }
}
