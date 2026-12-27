//! Injecting on Linux: a uinput virtual mouse, keyboard and gamepads.

use super::{Event, Injector};
use crate::evdev::{
    ABS_RX, ABS_RY, ABS_RZ, ABS_X, ABS_Y, ABS_Z, BTN_EXTRA, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT,
    BTN_SIDE, EV_ABS, EV_KEY, EV_REL, EV_SYN, PAD_KEYS, REL_HWHEEL, REL_WHEEL, REL_X, REL_Y,
    SYN_REPORT,
};
use std::io;
use std::os::fd::RawFd;

// uinput ioctls (x86-64/most arches): _IO('U',1), _IOW('U',100..103, sizeof(int)).
const UI_DEV_CREATE: libc::c_ulong = 0x5501;
const UI_DEV_DESTROY: libc::c_ulong = 0x5502;
const UI_SET_EVBIT: libc::c_ulong = 0x4004_5564;
const UI_SET_KEYBIT: libc::c_ulong = 0x4004_5565;
const UI_SET_RELBIT: libc::c_ulong = 0x4004_5566;
const UI_SET_ABSBIT: libc::c_ulong = 0x4004_5567;
const KEY_LEFTCTRL: u16 = 29;
const KEY_LEFTALT: u16 = 56;
const KEY_DELETE: u16 = 111;
const ABS_CNT: usize = 64;
/// The pointer is absolute over the captured picture, 0..=65535 each axis.
const ABS_MAX: i32 = 65535;

#[repr(C)]
struct InputId {
    bustype: u16,
    vendor: u16,
    product: u16,
    version: u16,
}

#[repr(C)]
struct UinputUserDev {
    name: [libc::c_char; 80],
    id: InputId,
    ff_effects_max: u32,
    absmax: [i32; ABS_CNT],
    absmin: [i32; ABS_CNT],
    absfuzz: [i32; ABS_CNT],
    absflat: [i32; ABS_CNT],
}

#[repr(C)]
struct InputEvent {
    time: libc::timeval,
    type_: u16,
    code: u16,
    value: i32,
}

/// A uinput virtual mouse and keyboard (pointing absolutely), with a relative mouse
/// and gamepads made when first used (R.25 stage 2: kept apart, as a desktop takes a
/// device with absolute axes for a tablet); destroyed on drop.
pub struct Uinput {
    fd: RawFd,
    rel: Option<Box<Uinput>>,
    pads: [Option<PadDevice>; 4],
}

/// A gamepad device, with the buttons and axes it last sent.
type PadDevice = (Box<Uinput>, u32, [i16; 6]);

/// What a uinput device has: its name, keys, relative axes, absolute axes and ranges.
struct Spec<'a> {
    name: &'a str,
    keys: &'a [u16],
    rels: &'a [u16],
    abs: &'a [(u16, i32, i32)],
}

/// [`crate::evdev::PAD_AXES`] with their ranges.
const PAD_RANGES: [(u16, i32, i32); 6] = [
    (ABS_X, -32768, 32767),
    (ABS_Y, -32768, 32767),
    (ABS_RX, -32768, 32767),
    (ABS_RY, -32768, 32767),
    (ABS_Z, 0, 32767),
    (ABS_RZ, 0, 32767),
];

// SAFETY: the fd is owned and only used through &mut self or on drop.
unsafe impl Send for Uinput {}

fn set(fd: RawFd, req: libc::c_ulong, val: libc::c_int) -> io::Result<()> {
    if unsafe { libc::ioctl(fd, req as _, val) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

impl Uinput {
    /// Opens `/dev/uinput` and creates the device (needs write access, i.e. root or a
    /// udev rule).
    pub fn open() -> io::Result<Uinput> {
        // Every keyboard key, and the mouse buttons; the wheel; the pointer absolute.
        let mut keys: Vec<u16> = (1..=255).collect();
        keys.extend([BTN_LEFT, BTN_RIGHT, BTN_MIDDLE, BTN_SIDE, BTN_EXTRA]);
        Uinput::create(&Spec {
            name: "IDN Remote Support",
            keys: &keys,
            rels: &[REL_WHEEL, REL_HWHEEL],
            abs: &[(ABS_X, 0, ABS_MAX), (ABS_Y, 0, ABS_MAX)],
        })
    }

    /// A device as `spec` says.
    fn create(spec: &Spec) -> io::Result<Uinput> {
        let fd =
            // SAFETY: a NUL-terminated path; the descriptor is checked below.
            unsafe { libc::open(c"/dev/uinput".as_ptr(), libc::O_WRONLY | libc::O_NONBLOCK) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let u = Uinput {
            fd,
            rel: None,
            pads: Default::default(),
        };
        u.setup(spec)?;
        Ok(u)
    }

    fn setup(&self, spec: &Spec) -> io::Result<()> {
        let fd = self.fd;
        set(fd, UI_SET_EVBIT, EV_SYN as libc::c_int)?;
        if !spec.keys.is_empty() {
            set(fd, UI_SET_EVBIT, EV_KEY as libc::c_int)?;
        }
        if !spec.rels.is_empty() {
            set(fd, UI_SET_EVBIT, EV_REL as libc::c_int)?;
        }
        if !spec.abs.is_empty() {
            set(fd, UI_SET_EVBIT, EV_ABS as libc::c_int)?;
        }
        for &key in spec.keys {
            set(fd, UI_SET_KEYBIT, key as libc::c_int)?;
        }
        for &rel in spec.rels {
            set(fd, UI_SET_RELBIT, rel as libc::c_int)?;
        }
        for &(abs, ..) in spec.abs {
            set(fd, UI_SET_ABSBIT, abs as libc::c_int)?;
        }
        // SAFETY: uinput_user_dev is integers and arrays; all zeros is valid.
        let mut dev: UinputUserDev = unsafe { std::mem::zeroed() };
        for (i, b) in spec.name.bytes().take(79).enumerate() {
            dev.name[i] = b as libc::c_char;
        }
        dev.id = InputId {
            bustype: 0x03, // USB
            vendor: 0x1d6b,
            product: 0x0001,
            version: 1,
        };
        for &(abs, min, max) in spec.abs {
            dev.absmin[abs as usize] = min;
            dev.absmax[abs as usize] = max;
        }
        // SAFETY: `fd` is ours; one whole `UinputUserDev`, repr(C) as the kernel's
        // uinput_user_dev.
        let n = unsafe {
            libc::write(
                fd,
                &dev as *const _ as *const libc::c_void,
                std::mem::size_of::<UinputUserDev>(),
            )
        };
        if n != std::mem::size_of::<UinputUserDev>() as isize {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` is ours, set up above; UI_DEV_CREATE takes no argument.
        if unsafe { libc::ioctl(fd, UI_DEV_CREATE as _) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn emit(&self, type_: u16, code: u16, value: i32) -> io::Result<()> {
        let ev = InputEvent {
            time: libc::timeval {
                tv_sec: 0,
                tv_usec: 0,
            },
            type_,
            code,
            value,
        };
        // SAFETY: `self.fd` is ours while `self` lives; one whole repr(C) input_event.
        let n = unsafe {
            libc::write(
                self.fd,
                &ev as *const _ as *const libc::c_void,
                std::mem::size_of::<InputEvent>(),
            )
        };
        if n != std::mem::size_of::<InputEvent>() as isize {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn syn(&self) -> io::Result<()> {
        self.emit(EV_SYN, SYN_REPORT, 0)
    }
}

impl Drop for Uinput {
    fn drop(&mut self) {
        // SAFETY: `self.fd` is ours, destroyed and closed once, here.
        unsafe {
            libc::ioctl(self.fd, UI_DEV_DESTROY as _);
            libc::close(self.fd);
        }
    }
}

impl Injector for Uinput {
    fn inject(&mut self, e: &Event) -> io::Result<Option<String>> {
        match e {
            Event::Move { x, y } => {
                self.emit(EV_ABS, ABS_X, (*x).min(65535) as i32)?;
                self.emit(EV_ABS, ABS_Y, (*y).min(65535) as i32)?;
                self.syn()?;
            }
            Event::Button { button, down } => {
                let code = match button.as_str() {
                    "left" => BTN_LEFT,
                    "right" => BTN_RIGHT,
                    "middle" => BTN_MIDDLE,
                    "back" => BTN_SIDE,
                    "forward" => BTN_EXTRA,
                    _ => return Ok(None),
                };
                self.emit(EV_KEY, code, *down as i32)?;
                self.syn()?;
            }
            Event::Wheel { dx, dy } => {
                if *dy != 0 {
                    self.emit(EV_REL, REL_WHEEL, super::wheel_notches(*dy))?;
                }
                if *dx != 0 {
                    self.emit(EV_REL, REL_HWHEEL, super::wheel_notches(*dx))?;
                }
                self.syn()?;
            }
            Event::Key { code, down } => {
                if let Some(k) = super::linux_keycode(code) {
                    self.emit(EV_KEY, k, *down as i32)?;
                    self.syn()?;
                } else {
                    super::unknown_key(code);
                }
            }
            Event::Cad => {
                for (k, v) in [
                    (KEY_LEFTCTRL, 1),
                    (KEY_LEFTALT, 1),
                    (KEY_DELETE, 1),
                    (KEY_DELETE, 0),
                    (KEY_LEFTALT, 0),
                    (KEY_LEFTCTRL, 0),
                ] {
                    self.emit(EV_KEY, k, v)?;
                }
                self.syn()?;
            }
            Event::Rel { dx, dy } => {
                if self.rel.is_none() {
                    self.rel = Some(Box::new(Uinput::create(&Spec {
                        name: "IDN Remote Mouse",
                        keys: &[BTN_LEFT, BTN_RIGHT, BTN_MIDDLE],
                        rels: &[REL_X, REL_Y],
                        abs: &[],
                    })?));
                }
                let m = self.rel.as_ref().expect("made above");
                if *dx != 0 {
                    m.emit(EV_REL, REL_X, *dx)?;
                }
                if *dy != 0 {
                    m.emit(EV_REL, REL_Y, *dy)?;
                }
                m.syn()?;
            }
            Event::Pad { id, buttons, axes } => {
                let slot = &mut self.pads[(*id as usize).min(3)];
                if slot.is_none() {
                    let name = format!("IDN Gamepad {}", (*id).min(3) + 1);
                    let pad = Uinput::create(&Spec {
                        name: &name,
                        keys: &PAD_KEYS,
                        rels: &[],
                        abs: &PAD_RANGES,
                    })?;
                    *slot = Some((Box::new(pad), 0, [0, 0, 0, 0, 0, 0]));
                }
                let (pad, last_b, last_a) = slot.as_mut().expect("made above");
                // Only what changed.
                for (bit, &key) in PAD_KEYS.iter().enumerate() {
                    let (now, was) = (buttons >> bit & 1, *last_b >> bit & 1);
                    if now != was {
                        pad.emit(EV_KEY, key, now as i32)?;
                    }
                }
                for (k, &(abs, min, max)) in PAD_RANGES.iter().enumerate() {
                    if axes[k] != last_a[k] {
                        pad.emit(EV_ABS, abs, (axes[k] as i32).clamp(min, max))?;
                    }
                }
                pad.syn()?;
                (*last_b, *last_a) = (*buttons, *axes);
            }
            // The clipboard is the desktop's, not uinput's: through its own tools.
            Event::ClipboardSet { text } => crate::clipboard::set(text)?,
            Event::ClipboardGet => return Ok(crate::clipboard::get()),
        }
        Ok(None)
    }
}
