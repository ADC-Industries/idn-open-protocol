//! A TV over HDMI-CEC (idn-display.md §D.8.11, §D.8.12), the TV's own control line on the
//! HDMI cable: on, its input switched to this machine, standby, its power, and its volume
//! by the remote's keys. By Linux's CEC framework (`/dev/cecN`: a graphics card's own
//! adapter, or a USB one); on other systems there is no adapter and every call says so
//! ([`NO_CEC`]), so a host needs no `cfg` of its own.
//!
//! ```no_run
//! let tv = idn_cec::Tv::open(idn_cec::Which::Auto)?;
//! tv.on(true)?;
//! tv.volume_up(2)?;
//! # Ok::<(), String>(())
//! ```
//!
//! The messages are the same on every bus ([`Bus`]): [`Tv::on_bus`] takes another.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::{Adapter, adapter_on};

/// The answer where the machine has no HDMI-CEC.
pub const NO_CEC: &str = "no HDMI-CEC on this machine (Linux with a CEC adapter: the \
     graphics card's own, or a USB one)";
/// No physical address: nothing (on) at the other end of the cable.
pub const NO_PHYS: u16 = 0xffff;
/// A bus's error for a question the TV refused (it has no answer to it).
pub const REFUSED: &str = "the TV refused the question";
/// The name a TV shows for this machine unless the host gives one ([`Tv::open_as`]).
pub const NAME: &str = "IDN";
/// The most volume steps one call takes.
pub const STEPS_MOST: u32 = 20;

/// The TV's logical address, the Audio System's (a sound bar or receiver), and every
/// device's (a broadcast).
const TV: u8 = 0;
const AUDIO_SYSTEM: u8 = 5;
const BROADCAST: u8 = 15;
/// Opcodes: the TV on and showing; this machine the source it shows; standby; the
/// power asked, and its answer; a key of the remote pressed and let go; the sound asked,
/// and its answer.
const IMAGE_VIEW_ON: u8 = 0x04;
const ACTIVE_SOURCE: u8 = 0x82;
const STANDBY: u8 = 0x36;
const GIVE_DEVICE_POWER_STATUS: u8 = 0x8f;
const REPORT_POWER_STATUS: u8 = 0x90;
const USER_CONTROL_PRESSED: u8 = 0x44;
const USER_CONTROL_RELEASED: u8 = 0x45;
const GIVE_AUDIO_STATUS: u8 = 0x71;
const REPORT_AUDIO_STATUS: u8 = 0x7a;
/// The remote's keys.
const KEY_VOLUME_UP: u8 = 0x41;
const KEY_VOLUME_DOWN: u8 = 0x42;
const KEY_MUTE: u8 = 0x43;
const KEY_MUTE_FUNCTION: u8 = 0x65;
const KEY_RESTORE_VOLUME_FUNCTION: u8 = 0x66;

/// One adapter, as the messages need it.
pub trait Bus {
    /// This machine's place on the cable as the TV sees it ([`NO_PHYS`]: no TV there).
    fn phys(&mut self) -> Result<u16, String>;
    /// This machine's logical address on the bus (one claimed as a player where the
    /// adapter has none); 15: unregistered.
    fn own(&mut self) -> Result<u8, String>;
    /// `msg` sent and taken by its receiver; with `reply`, the receiver's answer of that
    /// opcode (its bytes, the header first), [`REFUSED`] when it refused the question.
    fn send(&mut self, msg: &[u8], reply: Option<u8>) -> Result<Vec<u8>, String>;
    /// The adapter is no more (unplugged): this bus answers nothing from now on.
    fn gone(&self) -> bool {
        false
    }
}

/// A TV's power, as it says it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Power {
    On,
    Standby,
    TurningOn,
    TurningOff,
}

/// A TV's sound, as it or its sound bar or receiver says it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Audio {
    /// 0–100; `None`: it says its mute only.
    pub volume: Option<u8>,
    pub muted: bool,
    /// Who said it.
    pub from: AudioFrom,
}

/// Who said the sound: the TV, or the Audio System it plays through (a sound bar or
/// receiver).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioFrom {
    Tv,
    AudioSystem,
}

impl AudioFrom {
    fn addr(self) -> u8 {
        match self {
            AudioFrom::Tv => TV,
            AudioFrom::AudioSystem => AUDIO_SYSTEM,
        }
    }

    fn other(self) -> AudioFrom {
        match self {
            AudioFrom::Tv => AudioFrom::AudioSystem,
            AudioFrom::AudioSystem => AudioFrom::Tv,
        }
    }
}

/// `bus`'s address checked and this machine's address on it.
fn ready(bus: &mut dyn Bus) -> Result<u8, String> {
    if bus.phys()? == NO_PHYS {
        return Err("no TV on this output (none plugged in, or it's off at the wall)".into());
    }
    bus.own()
}

/// The TV turned on; with `input`, its input switched to this machine too.
pub fn on(bus: &mut dyn Bus, input: bool) -> Result<(), String> {
    let me = ready(bus)?;
    bus.send(&[me << 4 | TV, IMAGE_VIEW_ON], None)?;
    if input {
        let pa = bus.phys()?;
        bus.send(
            &[
                me << 4 | BROADCAST,
                ACTIVE_SOURCE,
                (pa >> 8) as u8,
                pa as u8,
            ],
            None,
        )?;
    }
    Ok(())
}

/// The TV sent to standby.
pub fn standby(bus: &mut dyn Bus) -> Result<(), String> {
    let me = ready(bus)?;
    bus.send(&[me << 4 | TV, STANDBY], None)?;
    Ok(())
}

/// A question's error in words: `what` it is the TV doesn't say, when it refused.
fn unsaid(e: String, what: &str) -> String {
    if e == REFUSED {
        format!("this TV doesn't say {what}")
    } else {
        e
    }
}

/// The TV's power, as it says it.
pub fn power(bus: &mut dyn Bus) -> Result<Power, String> {
    let me = ready(bus)?;
    let r = bus
        .send(
            &[me << 4 | TV, GIVE_DEVICE_POWER_STATUS],
            Some(REPORT_POWER_STATUS),
        )
        .map_err(|e| unsaid(e, "its power"))?;
    match r.get(2) {
        Some(0) => Ok(Power::On),
        Some(1) => Ok(Power::Standby),
        Some(2) => Ok(Power::TurningOn),
        Some(3) => Ok(Power::TurningOff),
        _ => Err(format!("the TV's power answer {r:02x?} isn't one known")),
    }
}

/// One key of the remote pressed and let go, sent to `to`.
fn key(bus: &mut dyn Bus, me: u8, to: u8, key: u8) -> Result<(), String> {
    bus.send(&[me << 4 | to, USER_CONTROL_PRESSED, key], None)?;
    bus.send(&[me << 4 | to, USER_CONTROL_RELEASED], None)?;
    Ok(())
}

/// The TV's volume `steps` up (or down): the remote's key that many times (1 to
/// [`STEPS_MOST`]). A TV that plays through a sound bar or receiver passes the keys on.
pub fn volume(bus: &mut dyn Bus, up: bool, steps: u32) -> Result<(), String> {
    if !(1..=STEPS_MOST).contains(&steps) {
        return Err(format!("steps: 1 to {STEPS_MOST}"));
    }
    let me = ready(bus)?;
    let k = if up { KEY_VOLUME_UP } else { KEY_VOLUME_DOWN };
    for _ in 0..steps {
        key(bus, me, TV, k)?;
    }
    Ok(())
}

/// The TV muted (`Some(true)`), unmuted (`Some(false)`) or the other of what it is
/// (`None`: the remote's mute key, which only changes over). For a wanted state the sound
/// is asked first (as [`audio`]) and the mute key pressed when it differs, sent to whoever
/// said it; where neither the TV nor its Audio System says it, the remote's Mute Function
/// or Restore Volume Function key is pressed instead, which sets the state either way.
/// Whether a key was pressed.
pub fn mute(bus: &mut dyn Bus, muted: Option<bool>) -> Result<bool, String> {
    muting(bus, muted, AudioFrom::Tv).map(|(pressed, _)| pressed)
}

/// [`mute`], the sound asked of `first` first; whether a key was pressed, and who said
/// the sound.
fn muting(
    bus: &mut dyn Bus,
    muted: Option<bool>,
    first: AudioFrom,
) -> Result<(bool, Option<AudioFrom>), String> {
    let me = ready(bus)?;
    let Some(want) = muted else {
        key(bus, me, TV, KEY_MUTE)?;
        return Ok((true, None));
    };
    match sound(bus, me, first) {
        Ok(now) if now.muted == want => Ok((false, Some(now.from))),
        Ok(now) => {
            key(bus, me, now.from.addr(), KEY_MUTE)?;
            Ok((true, Some(now.from)))
        }
        Err(_) => {
            let k = if want {
                KEY_MUTE_FUNCTION
            } else {
                KEY_RESTORE_VOLUME_FUNCTION
            };
            key(bus, me, TV, k)?;
            Ok((true, None))
        }
    }
}

/// The TV's volume and mute, as it says them; where it refuses or doesn't answer, as its
/// Audio System (a sound bar or receiver) says them. Many TVs answer only while their own
/// speakers play, some never. An ask not answered holds about a second, so two hold about
/// two.
pub fn audio(bus: &mut dyn Bus) -> Result<Audio, String> {
    let me = ready(bus)?;
    sound(bus, me, AudioFrom::Tv)
}

/// The sound asked of `first`, then of the other where it refuses or doesn't answer.
fn sound(bus: &mut dyn Bus, me: u8, first: AudioFrom) -> Result<Audio, String> {
    let mut tv_err = String::new();
    for from in [first, first.other()] {
        match sound_of(bus, me, from) {
            Ok(a) => return Ok(a),
            Err(e) if from == AudioFrom::Tv => tv_err = e,
            Err(_) => {}
        }
    }
    Err(if tv_err == REFUSED {
        "this TV doesn't say its volume, nor a sound bar or receiver on it".into()
    } else {
        tv_err
    })
}

/// The sound as `from` says it.
fn sound_of(bus: &mut dyn Bus, me: u8, from: AudioFrom) -> Result<Audio, String> {
    let r = bus.send(
        &[me << 4 | from.addr(), GIVE_AUDIO_STATUS],
        Some(REPORT_AUDIO_STATUS),
    )?;
    let b = *r
        .get(2)
        .ok_or_else(|| format!("the sound answer {r:02x?} isn't one known"))?;
    let v = b & 0x7f;
    Ok(Audio {
        volume: (v <= 100).then_some(v),
        muted: b & 0x80 != 0,
        from,
    })
}

/// Whether the kernel's connector `drm` (`HDMI-A-1`) is the desktop's screen `screen`
/// (`HDMI-A-1` on Wayland and with no desktop, `HDMI-1` or `HDMI1` on X11).
pub fn same_connector(drm: &str, screen: &str) -> bool {
    fn plain(s: &str) -> String {
        s.to_ascii_uppercase()
            .replace("HDMI-A-", "HDMI-")
            .replace('-', "")
    }
    drm == screen || plain(drm) == plain(screen)
}

/// The adapter a screen's TV is reached by.
#[derive(Debug, PartialEq)]
pub enum Found {
    /// The machine has none.
    None,
    /// None for this screen; the machine's.
    NotThis(Vec<PathBuf>),
    At(PathBuf),
    Err(String),
}

/// An adapter of this machine, as it says itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdapterInfo {
    /// `/dev/cec0`.
    pub device: PathBuf,
    /// Its driver's name for it.
    pub name: String,
    /// The screen connector it is on (`HDMI-A-1`), when it says.
    pub connector: Option<String>,
    /// This machine's place on the TV's inputs (`0x1000`: its first), when a TV is there.
    pub physical_address: Option<u16>,
    /// Whether a program has claimed an address on it.
    pub claimed: bool,
}

/// This machine's adapters, in order; none on a system without HDMI-CEC. Nothing is
/// claimed by asking. One that can't be opened is left out.
pub fn adapters() -> Vec<AdapterInfo> {
    #[cfg(target_os = "linux")]
    {
        linux::paths()
            .iter()
            .filter_map(|p| Adapter::open(p, "").ok())
            .map(|mut a| a.info())
            .collect()
    }
    #[cfg(not(target_os = "linux"))]
    Vec::new()
}

/// Which adapter a [`Tv`] is on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Which {
    /// The machine's only adapter.
    Auto,
    /// The one on this screen connector (`HDMI-A-1`, or the desktop's `HDMI-1`, `HDMI1`).
    Connector(String),
    /// This device (`/dev/cec0`): a USB adapter, or one that can't say its connector.
    Device(PathBuf),
}

/// The adapter `which` names now, opened.
fn open_bus(which: &Which, name: &str) -> Result<Box<dyn Bus + Send>, String> {
    #[cfg(target_os = "linux")]
    {
        let listed = |all: &[PathBuf]| {
            let l: Vec<String> = all.iter().map(|p| p.display().to_string()).collect();
            l.join(", ")
        };
        let path = match which {
            Which::Device(p) => p.clone(),
            Which::Auto => {
                let mut all = linux::paths();
                match all.len() {
                    0 => return Err(NO_CEC.into()),
                    1 => all.remove(0),
                    _ => {
                        return Err(format!(
                            "this machine has several HDMI-CEC adapters: name a connector \
                             or one of {}",
                            listed(&all)
                        ));
                    }
                }
            }
            Which::Connector(c) => match adapter_on(c, false) {
                Found::At(p) => p,
                Found::None => return Err(NO_CEC.into()),
                Found::Err(e) => return Err(e),
                Found::NotThis(all) => {
                    return Err(format!(
                        "no HDMI-CEC adapter says it is on {c}: name one of {}",
                        listed(&all)
                    ));
                }
            },
        };
        Ok(Box::new(Adapter::open(&path, name)?))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (which, name);
        Err(NO_CEC.into())
    }
}

/// How a [`Tv`] opens its adapter again.
type Reopen = dyn Fn() -> Result<Box<dyn Bus + Send>, String> + Send + Sync;

/// A TV on one adapter. Clones are the same TV; its asks go one at a time. An adapter that
/// was unplugged is looked for again at the next ask, as [`Tv::open`] looked for it: a USB one
/// plugged in again may be another device (`/dev/cec1`), which [`Which::Device`] doesn't
/// follow.
#[derive(Clone)]
pub struct Tv {
    /// None once the adapter is gone, until it is opened again.
    bus: Arc<Mutex<Option<Box<dyn Bus + Send>>>>,
    /// Opens it again (not a bus the host gave).
    again: Option<Arc<Reopen>>,
    /// Whether the Audio System, not the TV, said the sound last (it is asked first).
    system_said: Arc<AtomicBool>,
}

impl Tv {
    /// The TV on adapter `which`, this machine named [`NAME`] on it.
    pub fn open(which: Which) -> Result<Tv, String> {
        Tv::open_as(which, NAME)
    }

    /// The TV on adapter `which`. Where the adapter has no logical address, one is
    /// claimed as a playback device at the first ask, and the TV shows this machine as
    /// `name` (14 bytes at most); an adapter another program set up is used as it is.
    pub fn open_as(which: Which, name: &str) -> Result<Tv, String> {
        if name.is_empty() || name.len() > 14 || !name.is_ascii() {
            return Err("name: 1 to 14 plain characters".into());
        }
        let name = name.to_owned();
        Tv::reopened(Arc::new(move || open_bus(&which, &name)))
    }

    /// The TV on the bus `open` gives, asked for another once that one is gone.
    fn reopened(open: Arc<Reopen>) -> Result<Tv, String> {
        Ok(Tv {
            bus: Arc::new(Mutex::new(Some(open()?))),
            again: Some(open),
            system_said: Arc::new(AtomicBool::new(false)),
        })
    }

    /// The TV on `bus`: another adapter than Linux's, or a test's.
    pub fn on_bus(bus: impl Bus + Send + 'static) -> Tv {
        let bus: Box<dyn Bus + Send> = Box::new(bus);
        Tv {
            bus: Arc::new(Mutex::new(Some(bus))),
            again: None,
            system_said: Arc::new(AtomicBool::new(false)),
        }
    }

    fn with<T>(&self, f: impl FnOnce(&mut dyn Bus) -> Result<T, String>) -> Result<T, String> {
        let mut kept = self.bus.lock().unwrap_or_else(|e| e.into_inner());
        if kept.is_none()
            && let Some(again) = &self.again
        {
            *kept = Some(again()?);
        }
        let Some(bus) = kept.as_mut() else {
            return Err(NO_CEC.into());
        };
        let done = f(bus.as_mut());
        if self.again.is_some() && bus.gone() {
            *kept = None;
        }
        done
    }

    /// Who is asked the sound first: who said it last.
    fn first(&self) -> AudioFrom {
        if self.system_said.load(Ordering::Relaxed) {
            AudioFrom::AudioSystem
        } else {
            AudioFrom::Tv
        }
    }

    fn said(&self, from: Option<AudioFrom>) {
        if let Some(f) = from {
            self.system_said
                .store(f == AudioFrom::AudioSystem, Ordering::Relaxed);
        }
    }

    /// The TV turned on; with `input`, its input switched to this machine too. Answered
    /// once the TV took the message.
    pub fn on(&self, input: bool) -> Result<(), String> {
        self.with(|b| on(b, input))
    }

    /// The TV sent to standby.
    pub fn standby(&self) -> Result<(), String> {
        self.with(standby)
    }

    /// The TV's power, as it says it.
    pub fn power(&self) -> Result<Power, String> {
        self.with(power)
    }

    /// Its volume `steps` up (1 to [`STEPS_MOST`]): see [`volume`].
    pub fn volume_up(&self, steps: u32) -> Result<(), String> {
        self.with(|b| volume(b, true, steps))
    }

    /// Its volume `steps` down.
    pub fn volume_down(&self, steps: u32) -> Result<(), String> {
        self.with(|b| volume(b, false, steps))
    }

    /// Muted, unmuted, or (`None`) changed over: see [`mute`]; the sound asked first of
    /// whoever said it last.
    pub fn mute(&self, muted: Option<bool>) -> Result<bool, String> {
        let (pressed, from) = self.with(|b| muting(b, muted, self.first()))?;
        self.said(from);
        Ok(pressed)
    }

    /// Its volume and mute, as it or its Audio System says them: see [`audio`]. Whoever
    /// said them last is asked first, the other where it doesn't answer.
    pub fn audio(&self) -> Result<Audio, String> {
        let a = self.with(|b| {
            let me = ready(b)?;
            sound(b, me, self.first())
        })?;
        self.said(Some(a.from));
        Ok(a)
    }

    /// The TV asked its power and sound now and every `every`, on a thread of its own (a
    /// TV that doesn't answer holds an ask a second; the sound, asked of the TV and its
    /// Audio System, up to two), and `f` called with the first answer and each one that
    /// differs from the last. Ends when the [`Watch`] is dropped.
    pub fn watch(&self, every: Duration, mut f: impl FnMut(&Seen) + Send + 'static) -> Watch {
        let stop = Arc::new(AtomicBool::new(false));
        let (tv, flag) = (self.clone(), stop.clone());
        let thread = std::thread::Builder::new()
            .name("idn-cec-watch".into())
            .spawn(move || {
                let mut last: Option<Seen> = None;
                while !flag.load(Ordering::Relaxed) {
                    let now = Seen {
                        power: tv.power(),
                        audio: tv.audio().ok(),
                    };
                    if last.as_ref() != Some(&now) {
                        f(&now);
                        last = Some(now);
                    }
                    std::thread::park_timeout(every);
                }
            })
            .ok();
        Watch { stop, thread }
    }
}

/// What a [`Tv::watch`] saw of its TV at one ask.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Seen {
    /// Its power, or why it couldn't be asked or didn't answer.
    pub power: Result<Power, String>,
    /// Its sound, where it or its Audio System says it.
    pub audio: Option<Audio>,
}

/// A [`Tv::watch`] going on; dropped, it ends (an ask under way finished first).
pub struct Watch {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Watch {
    /// The TV asked now, not at the next turn (after a command, to see what it did).
    pub fn now(&self) {
        if let Some(t) = &self.thread {
            t.thread().unpark();
        }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            t.thread().unpark();
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests;
