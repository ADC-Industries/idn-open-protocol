//! Injecting on Windows: `SendInput`, `SendSAS` for Ctrl+Alt+Del, and the clipboard.

use super::{Event, Injector};
use std::io;
use windows_sys::Win32::Foundation::{HANDLE, HGLOBAL, HWND};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
};
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryA};
use windows_sys::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows_sys::Win32::System::Ole::CF_UNICODETEXT;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSE_EVENT_FLAGS,
    MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
    MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN,
    MOUSEEVENTF_XUP, MOUSEINPUT, SendInput, VK_PAUSE,
};

/// Injects on Windows. `SendSAS` is loaded from sas.dll the first time Ctrl+Alt+Del
/// is asked for (it isn't in the import tables).
#[derive(Default)]
pub struct WinInjector {
    send_sas: Option<unsafe extern "system" fn(i32)>,
    sas_tried: bool,
}

// SAFETY: the function pointer is a plain extern fn from a loaded DLL.
unsafe impl Send for WinInjector {}

fn mouse(flags: MOUSE_EVENT_FLAGS, dx: i32, dy: i32, data: i32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data as u32,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn key(scan: u16, extended: bool, up: bool) -> INPUT {
    let mut flags: KEYBD_EVENT_FLAGS = KEYEVENTF_SCANCODE;
    if extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if up {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: 0,
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

/// The Pause key, by its virtual key: its scan code is a sequence `SendInput` has no
/// flag for.
fn pause(up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VK_PAUSE,
                wScan: 0,
                dwFlags: if up { KEYEVENTF_KEYUP } else { 0 },
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn send(inputs: &[INPUT]) -> io::Result<()> {
    // SAFETY: `inputs` is a live slice of `inputs.len()` INPUTs, each of the size given.
    let n = unsafe {
        SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            std::mem::size_of::<INPUT>() as i32,
        )
    };
    if n as usize == inputs.len() {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

impl Injector for WinInjector {
    fn inject(&mut self, e: &Event) -> io::Result<Option<String>> {
        match e {
            Event::Move { x, y } => {
                // Absolute over the whole virtual desktop, 0..=65535.
                send(&[mouse(
                    MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                    (*x).min(65535) as i32,
                    (*y).min(65535) as i32,
                    0,
                )])?;
            }
            Event::Button { button, down } => {
                let f = match (button.as_str(), down) {
                    ("left", true) => MOUSEEVENTF_LEFTDOWN,
                    ("left", false) => MOUSEEVENTF_LEFTUP,
                    ("right", true) => MOUSEEVENTF_RIGHTDOWN,
                    ("right", false) => MOUSEEVENTF_RIGHTUP,
                    ("middle", true) => MOUSEEVENTF_MIDDLEDOWN,
                    ("middle", false) => MOUSEEVENTF_MIDDLEUP,
                    // XBUTTON1 and XBUTTON2 in mouseData.
                    ("back" | "forward", d) => {
                        let x = if button == "back" { 1 } else { 2 };
                        let f = if *d {
                            MOUSEEVENTF_XDOWN
                        } else {
                            MOUSEEVENTF_XUP
                        };
                        send(&[mouse(f, 0, 0, x)])?;
                        return Ok(None);
                    }
                    _ => return Ok(None),
                };
                send(&[mouse(f, 0, 0, 0)])?;
            }
            Event::Wheel { dx, dy } => {
                let mut v = Vec::new();
                // Positive away from the user, as Windows' own (it was turned round:
                // the viewers' wheel scrolled the wrong way on Windows).
                // (Values from the viewer: bounded.)
                if *dy != 0 {
                    v.push(mouse(
                        MOUSEEVENTF_WHEEL,
                        0,
                        0,
                        super::wheel_notches(*dy) * 120,
                    ));
                }
                if *dx != 0 {
                    v.push(mouse(
                        MOUSEEVENTF_HWHEEL,
                        0,
                        0,
                        super::wheel_notches(*dx) * 120,
                    ));
                }
                if !v.is_empty() {
                    send(&v)?;
                }
            }
            Event::Key { code, down } => {
                if let Some((scan, ext)) = super::scancode(code) {
                    send(&[key(scan, ext, !*down)])?;
                } else if code == "Pause" {
                    send(&[pause(!*down)])?;
                } else {
                    super::unknown_key(code);
                }
            }
            Event::Cad => self.send_sas()?,
            Event::ClipboardSet { text } => set_clipboard(text)?,
            Event::ClipboardGet => return Ok(Some(get_clipboard().unwrap_or_default())),
            // Relative: as a mouse moves (Windows' pointer speed applies, as to one).
            Event::Rel { dx, dy } => send(&[mouse(MOUSEEVENTF_MOVE, *dx, *dy, 0)])?,
            // A virtual gamepad needs a signed driver (R.25 stage 2: open).
            Event::Pad { .. } => {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "gamepads on Windows need a driver this doesn't have yet",
                ));
            }
        }
        Ok(None)
    }
}

impl WinInjector {
    pub(super) fn send_sas(&mut self) -> io::Result<()> {
        if !self.sas_tried {
            self.sas_tried = true;
            // SAFETY: NUL-terminated names; sas.dll is never freed, so the pointer stays good,
            // and SendSAS is `void SendSAS(BOOL)`, the type of `send_sas`.
            unsafe {
                let lib = LoadLibraryA(c"sas.dll".as_ptr() as *const u8);
                if !lib.is_null() {
                    let p = GetProcAddress(lib, c"SendSAS".as_ptr() as *const u8);
                    self.send_sas = p.map(|p| std::mem::transmute(p));
                }
            }
        }
        match self.send_sas {
            // 0: the SAS goes to the whole desktop (needs the policy the installer sets).
            Some(f) => {
                // SAFETY: `f` is SendSAS from sas.dll, loaded for good (above).
                unsafe { f(0) };
                Ok(())
            }
            None => Err(io::Error::other(
                "SendSAS not available (sas.dll); the Ctrl+Alt+Del policy may be off",
            )),
        }
    }
}

/// Tries to open the clipboard, and the wait between two.
const CLIPBOARD_TRIES: u32 = 10;
const CLIPBOARD_WAIT: std::time::Duration = std::time::Duration::from_millis(10);

/// Opens the clipboard for `owner` (null: for no window), tried again for a moment
/// while another program has it open (a copy or a paste failed now and then).
fn open_clipboard(owner: HWND) -> io::Result<()> {
    let mut tried = 1;
    loop {
        // SAFETY: a window of the caller's own, or null; no memory of ours is passed.
        if unsafe { OpenClipboard(owner) } != 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        if tried >= CLIPBOARD_TRIES {
            return Err(e);
        }
        tried += 1;
        std::thread::sleep(CLIPBOARD_WAIT);
    }
}

pub(super) fn set_clipboard(text: &str) -> io::Result<()> {
    let wide = idn_common::win::wide(text);
    // SAFETY: the clipboard is opened before use and closed after; `h` holds `bytes` bytes, the
    // `wide.len()` u16s copied in; it is freed here unless the clipboard took it.
    unsafe {
        // Opened for a window of ours (a message-only one): opened for none,
        // EmptyClipboard leaves no owner and SetClipboardData then fails (a bug
        // round).
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, HWND_MESSAGE,
        };
        let class = idn_common::win::wide("STATIC");
        let owner = CreateWindowExW(
            0,
            class.as_ptr(),
            std::ptr::null(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null(),
        );
        if let Err(e) = open_clipboard(owner) {
            if !owner.is_null() {
                DestroyWindow(owner);
            }
            return Err(e);
        }
        EmptyClipboard();
        let bytes = wide.len() * 2;
        let h: HGLOBAL = GlobalAlloc(GMEM_MOVEABLE, bytes);
        let mut taken = false;
        if !h.is_null() {
            // The clipboard owns the memory only once it takes it: else it is freed
            // here (it leaked).
            let p = GlobalLock(h) as *mut u16;
            taken = !p.is_null() && {
                std::ptr::copy_nonoverlapping(wide.as_ptr(), p, wide.len());
                GlobalUnlock(h);
                !SetClipboardData(CF_UNICODETEXT as u32, h as HANDLE).is_null()
            };
            if !taken {
                windows_sys::Win32::Foundation::GlobalFree(h);
            }
        }
        let e = (!taken).then(io::Error::last_os_error);
        CloseClipboard();
        if !owner.is_null() {
            DestroyWindow(owner);
        }
        // (Said when it didn't take: it reported success, and a paste did nothing.)
        if let Some(e) = e {
            return Err(io::Error::other(format!(
                "the clipboard didn't take the text: {e}"
            )));
        }
    }
    Ok(())
}

pub(super) fn get_clipboard() -> Option<String> {
    // SAFETY: the clipboard is open while its data is read; the text is read only within
    // the memory block's size (another program may leave out the closing NUL).
    unsafe {
        open_clipboard(std::ptr::null_mut()).ok()?;
        let h = GetClipboardData(CF_UNICODETEXT as u32);
        let out = if !h.is_null() {
            let p = GlobalLock(h as HGLOBAL) as *const u16;
            if p.is_null() {
                None
            } else {
                let room = windows_sys::Win32::System::Memory::GlobalSize(h as HGLOBAL) / 2;
                let all = std::slice::from_raw_parts(p, room);
                let len = all.iter().position(|&c| c == 0).unwrap_or(room);
                let s = String::from_utf16_lossy(&all[..len]);
                GlobalUnlock(h as HGLOBAL);
                Some(s)
            }
        } else {
            None
        };
        CloseClipboard();
        out
    }
}
