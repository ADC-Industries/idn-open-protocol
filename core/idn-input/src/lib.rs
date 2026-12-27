//! Injecting mouse, keyboard and clipboard on this machine: the Node's remote
//! support (idn-site-manager.md §SM.10.4) and IDN remote control (R.25, idn-extensions.md
//! §E.25, through [`control`]). Keys travel as the browser's `KeyboardEvent.code` (a
//! physical key, so layouts don't matter) and are sent as PS/2 scan codes; the mouse as
//! an absolute position in 0..=65535 of the desktop. Both ask the person at the machine
//! first ([`ask`]) unless the site's unattended setting is on.
//!
//! Windows uses `SendInput`, with `SendSAS` for Ctrl+Alt+Del; Linux a uinput virtual
//! device (X11 and Wayland alike; `/dev/uinput` needs the user's access: `idn-node
//! install` adds the udev rule). Elsewhere, or when it can't open, a recording backend
//! counts events without acting; it is also what the tests use.

use idn_common::sync::LockOk as _;
pub mod ask;
pub mod clipboard;
pub mod control;
#[cfg(target_os = "linux")]
pub mod evdev;
mod keys;
#[cfg(target_os = "linux")]
mod uinput;
#[cfg(windows)]
mod win;

#[cfg(target_os = "linux")]
pub use keys::linux_keycode;
pub use keys::{scancode, unknown_key};
use serde::{Deserialize, Serialize};
use std::io;

/// One input event from a viewer. The browser sends these as JSON over its WebSocket;
/// the Site Manager forwards them to the machine as a `remote.input` command.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "lowercase")]
pub enum Event {
    /// Absolute pointer position, each axis 0..=65535 of the picture.
    Move { x: u32, y: u32 },
    /// A mouse button (`left`, `right`, `middle`, `back`, `forward`) going down or up.
    Button { button: String, down: bool },
    /// Wheel, in notches (positive up / right).
    Wheel { dx: i32, dy: i32 },
    /// A key by its `KeyboardEvent.code`, down or up.
    Key { code: String, down: bool },
    /// Ctrl+Alt+Del (SendSAS on Windows).
    Cad,
    /// Put text on the station's clipboard.
    ClipboardSet { text: String },
    /// Read the station's clipboard (the answer carries the text).
    ClipboardGet,
    /// The pointer moved by this many counts (a game's mouse; R.25 stage 2).
    Rel { dx: i32, dy: i32 },
    /// A gamepad's state: pad 0–3, buttons (`remote::PAD_BUTTONS`' bit order), axes (left
    /// x, y, right x, y, left and right triggers).
    Pad {
        id: u8,
        buttons: u32,
        axes: [i16; 6],
    },
}

/// The most wheel notches one event turns, each way.
const WHEEL_MAX: i32 = 100;

/// A wheel value from a viewer, bounded on every system (Linux injected it as sent; bug
/// run 2026-12).
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
fn wheel_notches(v: i32) -> i32 {
    v.clamp(-WHEEL_MAX, WHEEL_MAX)
}

/// What viewers have held down on this machine (keys, mouse buttons, gamepads), to let go
/// of when they go: a viewer whose connection dropped while holding Backspace or Ctrl left
/// it held here, the key repeating or every click a shortcut.
#[derive(Debug, Default)]
pub struct Held {
    keys: std::collections::BTreeSet<String>,
    buttons: std::collections::BTreeSet<String>,
    pads: std::collections::BTreeSet<u8>,
}

impl Held {
    /// Notes an event injected.
    pub fn note(&mut self, e: &Event) {
        match e {
            // (At most 256 held: a viewer's ever-new codes grew the set, and the release
            // at its end.)
            Event::Key { code, down: true } => {
                if self.keys.len() < 256 && code.len() <= 64 {
                    self.keys.insert(code.clone());
                }
            }
            Event::Key { code, down: false } => {
                self.keys.remove(code);
            }
            Event::Button { button, down: true } => {
                // (Capped as keys are: an unknown name is noted too.)
                if self.buttons.len() < 16 && button.len() <= 64 {
                    self.buttons.insert(button.clone());
                }
            }
            Event::Button {
                button,
                down: false,
            } => {
                self.buttons.remove(button);
            }
            Event::Pad { id, buttons, axes } => {
                if *buttons == 0 && axes.iter().all(|a| *a == 0) {
                    self.pads.remove(id);
                } else {
                    self.pads.insert(*id);
                }
            }
            _ => {}
        }
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.buttons.is_empty() && self.pads.is_empty()
    }

    /// The events that let go of everything held (and forgets it).
    pub fn release(&mut self) -> Vec<Event> {
        let mut out: Vec<Event> = std::mem::take(&mut self.keys)
            .into_iter()
            .map(|code| Event::Key { code, down: false })
            .collect();
        out.extend(
            std::mem::take(&mut self.buttons)
                .into_iter()
                .map(|button| Event::Button {
                    button,
                    down: false,
                }),
        );
        out.extend(
            std::mem::take(&mut self.pads)
                .into_iter()
                .map(|id| Event::Pad {
                    id,
                    buttons: 0,
                    axes: [0; 6],
                }),
        );
        out
    }
}

/// The most clipboard text taken or given, bytes (as a control message carries).
pub const MAX_CLIPBOARD: usize = idn_open_protocol::remote::MAX_CLIPBOARD;

#[cfg(windows)]
fn win_clipboard_get() -> Option<String> {
    win::get_clipboard()
}

#[cfg(windows)]
fn win_clipboard_set(text: &str) -> io::Result<()> {
    win::set_clipboard(text)
}

/// Ctrl+Alt+Del on this machine (Windows' SendSAS, from `sas.dll`): works from a service
/// (the IDN Node) where the policy allows services to (`SoftwareSASGeneration`, set by the
/// installer). Elsewhere an error: Linux takes Ctrl+Alt+Del as keys.
pub fn send_sas() -> io::Result<()> {
    #[cfg(windows)]
    {
        win::WinInjector::default().send_sas()
    }
    #[cfg(not(windows))]
    Err(io::Error::other("Ctrl+Alt+Del by SendSAS is Windows'"))
}

/// Injects input on this machine.
pub trait Injector: Send {
    /// Acts on one event; for [`Event::ClipboardGet`], returns the clipboard text.
    fn inject(&mut self, e: &Event) -> io::Result<Option<String>>;
}

/// The injector for this machine: `SendInput` on Windows, a uinput device on Linux, else
/// a recording backend. If the real one can't open (no `/dev/uinput`, no permission),
/// every event answers an error saying so (the viewer is told; it went nowhere without a
/// word before), and the rest of remote support still works.
pub fn injector() -> Box<dyn Injector> {
    // (Tests: recorded, whatever this machine has.)
    if idn_common::switches::on("IDN_INPUT_RECORD") {
        return Box::new(Recording::default());
    }
    #[cfg(windows)]
    {
        Box::new(win::WinInjector::default())
    }
    #[cfg(target_os = "linux")]
    {
        match uinput::Uinput::open() {
            Ok(u) => Box::new(u),
            Err(e) => {
                let why =
                    format!("input can't reach this machine's screen: no uinput device ({e})");
                idn_open_protocol::log::log(&format!("remote: {why}"));
                Box::new(Unavailable(why))
            }
        }
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        Box::new(Recording::default())
    }
}

/// An injector that can't inject: each event answers why.
#[cfg(target_os = "linux")]
struct Unavailable(String);

#[cfg(target_os = "linux")]
impl Injector for Unavailable {
    fn inject(&mut self, _: &Event) -> io::Result<Option<String>> {
        Err(io::Error::new(io::ErrorKind::Unsupported, self.0.clone()))
    }
}

/// Counts events without acting (tests; platforms with no real injector). Holds the last
/// clipboard text set, and returns it for a get.
#[derive(Default)]
pub struct Recording {
    pub events: std::sync::Arc<std::sync::Mutex<Vec<Event>>>,
    clipboard: String,
}

impl Injector for Recording {
    fn inject(&mut self, e: &Event) -> io::Result<Option<String>> {
        self.events.lock_ok().push(e.clone());
        match e {
            Event::ClipboardSet { text } => {
                self.clipboard = text.clone();
                Ok(None)
            }
            Event::ClipboardGet => Ok(Some(self.clipboard.clone())),
            _ => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_round_trip_as_json() {
        let e = Event::Key {
            code: "KeyA".into(),
            down: true,
        };
        let j = serde_json::to_string(&e).unwrap();
        assert_eq!(serde_json::from_str::<Event>(&j).unwrap(), e);
        assert!(j.contains("\"t\":\"key\""));
    }

    /// What is still held when a viewer goes is let go, each once; what it let go of itself
    /// is not.
    #[test]
    fn what_is_held_is_let_go() {
        let key = |code: &str, down| Event::Key {
            code: code.into(),
            down,
        };
        let button = |button: &str, down| Event::Button {
            button: button.into(),
            down,
        };
        let pad = |id, buttons, axes| Event::Pad { id, buttons, axes };
        let mut h = Held::default();
        assert!(h.is_empty());
        for e in [
            key("ControlLeft", true),
            key("KeyA", true),
            // (The key repeating.)
            key("KeyA", true),
            key("KeyB", true),
            key("KeyB", false),
            button("left", true),
            button("right", true),
            button("right", false),
            pad(0, 1, [0; 6]),
            pad(1, 0, [0, 0, 5, 0, 0, 0]),
            pad(2, 4, [0; 6]),
            pad(2, 0, [0; 6]),
            Event::Move { x: 1, y: 2 },
        ] {
            h.note(&e);
        }
        assert!(!h.is_empty());
        assert_eq!(
            h.release(),
            [
                key("ControlLeft", false),
                key("KeyA", false),
                button("left", false),
                pad(0, 0, [0; 6]),
                pad(1, 0, [0; 6]),
            ]
        );
        assert!(h.is_empty() && h.release().is_empty());
        // Ever-new names don't grow it without end.
        for k in 0..1000 {
            h.note(&key(&format!("Key{k}"), true));
            h.note(&button(&format!("b{k}"), true));
        }
        assert_eq!(h.release().len(), 256 + 16);
    }

    /// A viewer's wheel is bounded the same on every system (Linux took 2e9 notches).
    #[test]
    fn wheel_values_are_bounded() {
        assert_eq!(wheel_notches(2_000_000_000), WHEEL_MAX);
        assert_eq!(wheel_notches(i32::MIN), -WHEEL_MAX);
        assert_eq!(wheel_notches(-3), -3);
    }

    #[test]
    fn recording_keeps_and_answers_clipboard() {
        let mut inj = Recording::default();
        inj.inject(&Event::ClipboardSet { text: "hi".into() })
            .unwrap();
        assert_eq!(
            inj.inject(&Event::ClipboardGet).unwrap(),
            Some("hi".to_owned())
        );
        inj.inject(&Event::Move { x: 1, y: 2 }).unwrap();
        assert_eq!(inj.events.lock_ok().len(), 3);
    }
}
