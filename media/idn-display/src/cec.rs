//! The screens' TVs over HDMI-CEC (idn-display.md §D.8.11, §D.8.12) by the `idn-cec`
//! library: a screen's TV found by its `cec` setting, and the service's asks put to it,
//! one conversation at a time.

use idn_cec::{Adapter, Bus, Found};
use idn_common::sync::LockOk as _;
use idn_display_service::{TvAsk, TvAt, TvAudio, TvPower, TvSeen};
use std::path::PathBuf;
use std::sync::Mutex;

/// The name a TV shows for this machine.
const NAME: &str = "IDN Display";

/// The adapter `at`'s TV is reached by: its `cec` setting's device; else the one on its
/// connector, or the machine's only one where it is the only screen and the adapter can't
/// say its connector.
fn adapter_for(at: &TvAt) -> Found {
    if !at.cec.is_empty() {
        return Found::At(at.cec.clone().into());
    }
    idn_cec::adapter_on(&at.screen, at.only_screen)
}

/// A command's `f` on `at`'s TV, under `one`; `None`: no HDMI-CEC on this machine.
pub fn command<T>(
    at: &TvAt,
    one: &Mutex<()>,
    f: impl FnOnce(&mut dyn Bus) -> Result<T, String>,
) -> Option<Result<T, String>> {
    let p: PathBuf = match adapter_for(at) {
        Found::None => return None,
        Found::Err(e) => return Some(Err(e)),
        Found::NotThis(all) => {
            let all: Vec<String> = all.iter().map(|p| p.display().to_string()).collect();
            return Some(Err(format!(
                "no HDMI-CEC adapter says it is on this screen's connector: set its cec to \
                 one of {}",
                all.join(", ")
            )));
        }
        Found::At(p) => p,
    };
    let _one = one.lock_ok();
    Some(Adapter::open(&p, NAME).and_then(|mut a| f(&mut a)))
}

/// The power ask of a `tv` command.
pub fn ask(bus: &mut dyn Bus, ask: TvAsk) -> Result<(), String> {
    match ask {
        TvAsk::On => idn_cec::on(bus, false),
        TvAsk::Input => idn_cec::on(bus, true),
        TvAsk::Standby => idn_cec::standby(bus),
    }
}

/// `at`'s TV's power and sound, as it says them, under `one`; `None`: no adapter is the
/// screen's. Its sound is asked only of a TV that answered its power.
pub fn seen(at: &TvAt, one: &Mutex<()>) -> Option<TvSeen> {
    let failed = |e| TvSeen {
        power: Err(e),
        audio: None,
    };
    let p = match adapter_for(at) {
        Found::None | Found::NotThis(_) => return None,
        Found::Err(e) => return Some(failed(e)),
        Found::At(p) => p,
    };
    let _one = one.lock_ok();
    let mut a = match Adapter::open(&p, NAME) {
        Ok(a) => a,
        Err(e) => return Some(failed(e)),
    };
    Some(seen_on(&mut a))
}

/// The TV on `bus`'s power and sound.
fn seen_on(bus: &mut dyn Bus) -> TvSeen {
    let power = idn_cec::power(bus).map(|p| match p {
        idn_cec::Power::On => TvPower::On,
        idn_cec::Power::Standby => TvPower::Standby,
        idn_cec::Power::TurningOn => TvPower::TurningOn,
        idn_cec::Power::TurningOff => TvPower::TurningOff,
    });
    let audio = match power {
        Ok(_) => idn_cec::audio(bus).ok().map(|a| TvAudio {
            volume: a.volume,
            muted: a.muted,
        }),
        Err(_) => None,
    };
    TvSeen { power, audio }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A bus with a TV that answers its power (`0`: on) and, where given, its sound.
    struct FakeBus {
        power: u8,
        audio: Option<u8>,
        sent: Vec<Vec<u8>>,
    }

    impl Bus for FakeBus {
        fn phys(&mut self) -> Result<u16, String> {
            Ok(0x1000)
        }
        fn own(&mut self) -> Result<u8, String> {
            Ok(4)
        }
        fn send(&mut self, msg: &[u8], reply: Option<u8>) -> Result<Vec<u8>, String> {
            self.sent.push(msg.to_vec());
            match reply {
                None => Ok(msg.to_vec()),
                Some(0x90) => Ok(vec![0x04, 0x90, self.power]),
                Some(op) => match self.audio {
                    Some(b) => Ok(vec![0x04, op, b]),
                    None => Err(idn_cec::REFUSED.into()),
                },
            }
        }
    }

    #[test]
    fn the_services_asks_on_the_bus() {
        let bus = |audio| FakeBus {
            power: 0,
            audio,
            sent: Vec::new(),
        };
        let mut b = bus(None);
        ask(&mut b, TvAsk::Input).unwrap();
        assert_eq!(b.sent, [vec![0x40, 0x04], vec![0x4f, 0x82, 0x10, 0x00]]);
        let mut b = bus(None);
        ask(&mut b, TvAsk::Standby).unwrap();
        assert_eq!(b.sent, [vec![0x40, 0x36]]);
        // Its power and sound; a TV that doesn't say its sound is no error.
        let mut b = bus(Some(0x80 | 35));
        assert_eq!(
            seen_on(&mut b),
            TvSeen {
                power: Ok(TvPower::On),
                audio: Some(TvAudio {
                    volume: Some(35),
                    muted: true
                })
            }
        );
        let mut b = bus(None);
        assert_eq!(
            seen_on(&mut b),
            TvSeen {
                power: Ok(TvPower::On),
                audio: None
            }
        );
        // A setting's device is taken as it is.
        let at = TvAt {
            screen: "HDMI-A-1".into(),
            cec: "/dev/cec3".into(),
            only_screen: false,
        };
        assert_eq!(adapter_for(&at), Found::At("/dev/cec3".into()));
    }
}
