//! The keys: each `KeyboardEvent.code`'s PS/2 scan code and Linux keycode, and what is said
//! of one not known here.

use idn_common::sync::LockOk as _;

/// The Linux evdev keycode for a `KeyboardEvent.code`. The base block's codes equal the
/// PS/2 set-1 scan codes ([`scancode`]); the extended (grey) keys, and the plain ones past
/// F12, have their own.
#[cfg(target_os = "linux")]
pub fn linux_keycode(code: &str) -> Option<u16> {
    match scancode(code) {
        // The base block, F11 and F12, and the key beside the left Shift.
        Some((c, false)) if c <= 0x58 => Some(c),
        // (Pause has no scan code of its own.)
        _ => Some(match code {
            "NumpadEnter" => 96,
            "ControlRight" => 97,
            "NumpadDivide" => 98,
            "PrintScreen" => 99,
            "AltRight" => 100,
            "Home" => 102,
            "ArrowUp" => 103,
            "PageUp" => 104,
            "ArrowLeft" => 105,
            "ArrowRight" => 106,
            "End" => 107,
            "ArrowDown" => 108,
            "PageDown" => 109,
            "Insert" => 110,
            "Delete" => 111,
            "NumpadEqual" => 117,
            "Pause" => 119,
            "NumpadComma" => 121,
            "Lang1" => 122,
            "Lang2" => 123,
            "IntlYen" => 124,
            "MetaLeft" => 125,
            "MetaRight" => 126,
            "ContextMenu" => 127,
            "IntlRo" => 89,
            "Convert" => 92,
            "KanaMode" => 93,
            "NonConvert" => 94,
            "F13" => 183,
            "F14" => 184,
            "F15" => 185,
            "F16" => 186,
            "F17" => 187,
            "F18" => 188,
            "F19" => 189,
            "F20" => 190,
            "F21" => 191,
            "F22" => 192,
            "F23" => 193,
            "F24" => 194,
            _ => return None,
        }),
    }
}

/// Unknown key names said in the log, at most (a viewer can send any).
const UNKNOWN_KEYS_SAID: usize = 32;

/// A key this machine has no code for, `code`: whether it is the first time, noted in
/// `said`.
fn first_unknown(said: &mut std::collections::BTreeSet<String>, code: &str) -> bool {
    said.len() < UNKNOWN_KEYS_SAID && code.len() <= 64 && said.insert(code.to_owned())
}

/// Says in the log, once for each, that the key `code` isn't known: it does nothing here.
pub fn unknown_key(code: &str) {
    static SAID: std::sync::Mutex<std::collections::BTreeSet<String>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    if first_unknown(&mut SAID.lock_ok(), code) {
        idn_open_protocol::log::log(&format!(
            "remote: the key {code:?} isn't known here: skipped"
        ));
    }
}

/// The PS/2 set-1 scan code for a `KeyboardEvent.code`, and whether it is an extended
/// key (the `E0` prefix: the grey navigation keys, the right-hand modifiers, the keypad
/// Enter and slash, Print Screen). Unknown codes return `None`; so does `Pause`, whose scan
/// code is a sequence of its own (the injectors send it their own way).
pub fn scancode(code: &str) -> Option<(u16, bool)> {
    let s = |c| Some((c, false));
    let e = |c| Some((c, true));
    match code {
        "Escape" => s(0x01),
        "Digit1" => s(0x02),
        "Digit2" => s(0x03),
        "Digit3" => s(0x04),
        "Digit4" => s(0x05),
        "Digit5" => s(0x06),
        "Digit6" => s(0x07),
        "Digit7" => s(0x08),
        "Digit8" => s(0x09),
        "Digit9" => s(0x0A),
        "Digit0" => s(0x0B),
        "Minus" => s(0x0C),
        "Equal" => s(0x0D),
        "Backspace" => s(0x0E),
        "Tab" => s(0x0F),
        "KeyQ" => s(0x10),
        "KeyW" => s(0x11),
        "KeyE" => s(0x12),
        "KeyR" => s(0x13),
        "KeyT" => s(0x14),
        "KeyY" => s(0x15),
        "KeyU" => s(0x16),
        "KeyI" => s(0x17),
        "KeyO" => s(0x18),
        "KeyP" => s(0x19),
        "BracketLeft" => s(0x1A),
        "BracketRight" => s(0x1B),
        "Enter" => s(0x1C),
        "ControlLeft" => s(0x1D),
        "KeyA" => s(0x1E),
        "KeyS" => s(0x1F),
        "KeyD" => s(0x20),
        "KeyF" => s(0x21),
        "KeyG" => s(0x22),
        "KeyH" => s(0x23),
        "KeyJ" => s(0x24),
        "KeyK" => s(0x25),
        "KeyL" => s(0x26),
        "Semicolon" => s(0x27),
        "Quote" => s(0x28),
        "Backquote" => s(0x29),
        "ShiftLeft" => s(0x2A),
        "Backslash" => s(0x2B),
        "KeyZ" => s(0x2C),
        "KeyX" => s(0x2D),
        "KeyC" => s(0x2E),
        "KeyV" => s(0x2F),
        "KeyB" => s(0x30),
        "KeyN" => s(0x31),
        "KeyM" => s(0x32),
        "Comma" => s(0x33),
        "Period" => s(0x34),
        "Slash" => s(0x35),
        "ShiftRight" => s(0x36),
        "NumpadMultiply" => s(0x37),
        "AltLeft" => s(0x38),
        "Space" => s(0x39),
        "CapsLock" => s(0x3A),
        "F1" => s(0x3B),
        "F2" => s(0x3C),
        "F3" => s(0x3D),
        "F4" => s(0x3E),
        "F5" => s(0x3F),
        "F6" => s(0x40),
        "F7" => s(0x41),
        "F8" => s(0x42),
        "F9" => s(0x43),
        "F10" => s(0x44),
        "NumLock" => s(0x45),
        "ScrollLock" => s(0x46),
        "Numpad7" => s(0x47),
        "Numpad8" => s(0x48),
        "Numpad9" => s(0x49),
        "NumpadSubtract" => s(0x4A),
        "Numpad4" => s(0x4B),
        "Numpad5" => s(0x4C),
        "Numpad6" => s(0x4D),
        "NumpadAdd" => s(0x4E),
        "Numpad1" => s(0x4F),
        "Numpad2" => s(0x50),
        "Numpad3" => s(0x51),
        "Numpad0" => s(0x52),
        "NumpadDecimal" => s(0x53),
        // Beside the left Shift on ISO keyboards.
        "IntlBackslash" => s(0x56),
        "F11" => s(0x57),
        "F12" => s(0x58),
        "NumpadEqual" => s(0x59),
        "F13" => s(0x64),
        "F14" => s(0x65),
        "F15" => s(0x66),
        "F16" => s(0x67),
        "F17" => s(0x68),
        "F18" => s(0x69),
        "F19" => s(0x6A),
        "F20" => s(0x6B),
        "F21" => s(0x6C),
        "F22" => s(0x6D),
        "F23" => s(0x6E),
        "F24" => s(0x76),
        // Japanese, Korean and Brazilian keyboards' own.
        "KanaMode" => s(0x70),
        "Lang2" => s(0x71),
        "Lang1" => s(0x72),
        "IntlRo" => s(0x73),
        "Convert" => s(0x79),
        "NonConvert" => s(0x7B),
        "IntlYen" => s(0x7D),
        "NumpadComma" => s(0x7E),
        // Extended (E0) keys.
        "NumpadEnter" => e(0x1C),
        "ControlRight" => e(0x1D),
        "NumpadDivide" => e(0x35),
        "PrintScreen" => e(0x37),
        "AltRight" => e(0x38),
        "Home" => e(0x47),
        "ArrowUp" => e(0x48),
        "PageUp" => e(0x49),
        "ArrowLeft" => e(0x4B),
        "ArrowRight" => e(0x4D),
        "End" => e(0x4F),
        "ArrowDown" => e(0x50),
        "PageDown" => e(0x51),
        "Insert" => e(0x52),
        "Delete" => e(0x53),
        "MetaLeft" => e(0x5B),
        "MetaRight" => e(0x5C),
        "ContextMenu" => e(0x5D),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_scancodes() {
        assert_eq!(scancode("KeyA"), Some((0x1E, false)));
        assert_eq!(scancode("Enter"), Some((0x1C, false)));
        assert_eq!(scancode("ArrowUp"), Some((0x48, true)));
        assert_eq!(scancode("NumpadEnter"), Some((0x1C, true)));
        assert_eq!(scancode("IntlBackslash"), Some((0x56, false)));
        assert_eq!(scancode("IntlRo"), Some((0x73, false)));
        assert_eq!(scancode("PrintScreen"), Some((0x37, true)));
        assert_eq!(scancode("F13"), Some((0x64, false)));
        assert_eq!(scancode("F24"), Some((0x76, false)));
        assert_eq!(scancode("Nonsense"), None);
    }

    /// A key this machine doesn't know is said once, and a viewer sending ever-new names
    /// doesn't fill the log.
    #[test]
    fn an_unknown_key_is_said_once() {
        let mut said = std::collections::BTreeSet::new();
        assert!(first_unknown(&mut said, "BrowserBack"));
        assert!(!first_unknown(&mut said, "BrowserBack"));
        assert!(!first_unknown(&mut said, &"x".repeat(65)));
        let more = (0..1000)
            .filter(|k| first_unknown(&mut said, &format!("Key{k}")))
            .count();
        assert_eq!(more, UNKNOWN_KEYS_SAID - 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_keycodes() {
        // The base block equals the PS/2 scan code; extended keys have their own.
        assert_eq!(super::linux_keycode("KeyA"), Some(30)); // KEY_A
        assert_eq!(super::linux_keycode("Enter"), Some(28)); // KEY_ENTER
        assert_eq!(super::linux_keycode("ArrowUp"), Some(103)); // KEY_UP
        assert_eq!(super::linux_keycode("ControlRight"), Some(97)); // KEY_RIGHTCTRL
        assert_eq!(super::linux_keycode("Delete"), Some(111)); // KEY_DELETE
        assert_eq!(super::linux_keycode("F12"), Some(88)); // KEY_F12
        // The keys whose evdev code isn't their scan code.
        assert_eq!(super::linux_keycode("IntlBackslash"), Some(86)); // KEY_102ND
        assert_eq!(super::linux_keycode("IntlRo"), Some(89)); // KEY_RO
        assert_eq!(super::linux_keycode("PrintScreen"), Some(99)); // KEY_SYSRQ
        assert_eq!(super::linux_keycode("Pause"), Some(119)); // KEY_PAUSE
        assert_eq!(super::linux_keycode("F13"), Some(183)); // KEY_F13
        assert_eq!(super::linux_keycode("F24"), Some(194)); // KEY_F24
        assert_eq!(super::linux_keycode("Nonsense"), None);
    }
}
