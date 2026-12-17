use super::*;
use std::sync::mpsc;

/// A bus that answers as told and keeps what was sent.
#[derive(Clone)]
struct FakeBus(Arc<Mutex<Fake>>);

struct Fake {
    phys: u16,
    own: u8,
    power: Option<u8>,
    /// The sound's answer byte; `None`: the TV refuses the question.
    audio: Option<u8>,
    /// The Audio System's; `None`: none answers.
    system: Option<u8>,
    sent: Vec<Vec<u8>>,
}

impl FakeBus {
    fn set(&self, f: impl FnOnce(&mut Fake)) {
        f(&mut self.0.lock().unwrap());
    }
    fn sent(&self) -> Vec<Vec<u8>> {
        std::mem::take(&mut self.0.lock().unwrap().sent)
    }
}

impl Bus for FakeBus {
    fn phys(&mut self) -> Result<u16, String> {
        Ok(self.0.lock().unwrap().phys)
    }
    fn own(&mut self) -> Result<u8, String> {
        Ok(self.0.lock().unwrap().own)
    }
    fn send(&mut self, msg: &[u8], reply: Option<u8>) -> Result<Vec<u8>, String> {
        let mut f = self.0.lock().unwrap();
        f.sent.push(msg.to_vec());
        let back = (msg[0] & 0xf) << 4 | msg[0] >> 4;
        let to_system = msg[0] & 0xf == AUDIO_SYSTEM;
        match reply {
            None => {
                // (The mute key changes its receiver's mute over.)
                if msg[1..] == [USER_CONTROL_PRESSED, KEY_MUTE] {
                    let a = if to_system {
                        &mut f.system
                    } else {
                        &mut f.audio
                    };
                    *a = a.map(|v| v ^ 0x80);
                }
                Ok(msg.to_vec())
            }
            Some(REPORT_AUDIO_STATUS) if to_system => Ok(vec![
                back,
                0x7a,
                f.system.ok_or("the TV didn't answer in time")?,
            ]),
            Some(REPORT_AUDIO_STATUS) => Ok(vec![back, 0x7a, f.audio.ok_or(REFUSED)?]),
            Some(op) => {
                let p = f.power.ok_or("the TV didn't answer in time")?;
                Ok(vec![back, op, p])
            }
        }
    }
}

fn bus() -> FakeBus {
    FakeBus(Arc::new(Mutex::new(Fake {
        phys: 0x2100,
        own: 4,
        power: Some(1),
        audio: Some(30),
        system: None,
        sent: Vec::new(),
    })))
}

#[test]
fn the_messages_a_tv_is_sent() {
    let mut b = bus();
    on(&mut b, false).unwrap();
    assert_eq!(b.sent(), [vec![0x40, 0x04]]);
    on(&mut b, true).unwrap();
    assert_eq!(b.sent(), [vec![0x40, 0x04], vec![0x4f, 0x82, 0x21, 0x00]]);
    standby(&mut b).unwrap();
    assert_eq!(b.sent(), [vec![0x40, 0x36]]);
    // Its power, each answer.
    for (p, want) in [
        (0, Power::On),
        (1, Power::Standby),
        (2, Power::TurningOn),
        (3, Power::TurningOff),
    ] {
        b.set(|f| f.power = Some(p));
        assert_eq!(power(&mut b).unwrap(), want);
        assert_eq!(b.sent(), [vec![0x40, 0x8f]]);
    }
    b.set(|f| f.power = Some(9));
    assert!(power(&mut b).is_err());
    b.set(|f| f.power = None);
    assert!(power(&mut b).unwrap_err().contains("in time"));
    // Unregistered, it still asks (from address 15).
    let mut b = bus();
    b.set(|f| f.own = 15);
    on(&mut b, false).unwrap();
    assert_eq!(b.sent(), [vec![0xf0, 0x04]]);
    // No TV on the cable: nothing sent.
    b.set(|f| f.phys = NO_PHYS);
    assert!(on(&mut b, false).unwrap_err().contains("no TV"));
    assert!(power(&mut b).is_err());
    assert!(volume(&mut b, true, 1).is_err());
    assert!(mute(&mut b, None).is_err());
    assert!(audio(&mut b).is_err());
    assert!(b.sent().is_empty());
}

#[test]
fn the_volume_by_the_remotes_keys() {
    let mut b = bus();
    volume(&mut b, true, 2).unwrap();
    let (up, let_go) = (vec![0x40, 0x44, 0x41], vec![0x40, 0x45]);
    assert_eq!(
        b.sent(),
        [up.clone(), let_go.clone(), up.clone(), let_go.clone()]
    );
    volume(&mut b, false, 1).unwrap();
    assert_eq!(b.sent(), [vec![0x40, 0x44, 0x42], let_go.clone()]);
    for steps in [0, STEPS_MOST + 1] {
        assert!(volume(&mut b, true, steps).unwrap_err().contains("steps"));
    }
    assert!(b.sent().is_empty());
    // The sound as the TV says it: volume 30, not muted.
    assert_eq!(
        audio(&mut b).unwrap(),
        Audio {
            volume: Some(30),
            muted: false,
            from: AudioFrom::Tv
        }
    );
    assert_eq!(b.sent(), [vec![0x40, 0x71]]);
    // Muted: asked first, the key pressed as it wasn't; asked again, nothing pressed.
    let key = vec![0x40, 0x44, 0x43];
    assert!(mute(&mut b, Some(true)).unwrap());
    assert_eq!(b.sent(), [vec![0x40, 0x71], key.clone(), let_go.clone()]);
    assert!(!mute(&mut b, Some(true)).unwrap());
    assert_eq!(b.sent(), [vec![0x40, 0x71]]);
    assert!(audio(&mut b).unwrap().muted);
    assert!(mute(&mut b, Some(false)).unwrap());
    assert!(!audio(&mut b).unwrap().muted);
    b.sent();
    // Changed over: the key, nothing asked.
    assert!(mute(&mut b, None).unwrap());
    assert_eq!(b.sent(), [key.clone(), let_go.clone()]);
    // A volume the TV doesn't know.
    b.set(|f| f.audio = Some(0x80 | 0x7f));
    assert_eq!(
        audio(&mut b).unwrap(),
        Audio {
            volume: None,
            muted: true,
            from: AudioFrom::Tv
        }
    );
    // Neither the TV nor an Audio System says the sound: both asked; a wanted state by
    // the Mute Function and Restore Volume Function keys, nothing asked of them after.
    b.set(|f| f.audio = None);
    b.sent();
    assert!(
        audio(&mut b)
            .unwrap_err()
            .contains("doesn't say its volume")
    );
    let asked = [vec![0x40, 0x71], vec![0x45, 0x71]];
    assert_eq!(b.sent(), asked);
    assert!(mute(&mut b, Some(true)).unwrap());
    let mut want = asked.to_vec();
    want.extend([vec![0x40, 0x44, 0x65], let_go.clone()]);
    assert_eq!(b.sent(), want);
    assert!(mute(&mut b, Some(false)).unwrap());
    want.truncate(2);
    want.extend([vec![0x40, 0x44, 0x66], let_go.clone()]);
    assert_eq!(b.sent(), want);
    assert!(mute(&mut b, None).unwrap());
    assert_eq!(b.sent(), [key, let_go]);
}

#[test]
fn the_sound_from_a_sound_bar_or_receiver() {
    // The TV refuses, the Audio System answers: its answer, asked of it after the TV.
    let b = bus();
    b.set(|f| {
        f.audio = None;
        f.system = Some(20);
    });
    let want = Audio {
        volume: Some(20),
        muted: false,
        from: AudioFrom::AudioSystem,
    };
    assert_eq!(audio(&mut b.clone()).unwrap(), want);
    let (tv_ask, system_ask) = (vec![0x40, 0x71], vec![0x45, 0x71]);
    assert_eq!(b.sent(), [tv_ask.clone(), system_ask.clone()]);
    // A Tv asks whoever said it last first.
    let tv = Tv::on_bus(b.clone());
    assert_eq!(tv.audio().unwrap(), want);
    b.sent();
    assert_eq!(tv.audio().unwrap(), want);
    assert_eq!(b.sent(), std::slice::from_ref(&system_ask));
    // Its mute key goes to it, when the state differs only.
    assert!(tv.mute(Some(true)).unwrap());
    assert_eq!(
        b.sent(),
        [system_ask.clone(), vec![0x45, 0x44, 0x43], vec![0x45, 0x45]]
    );
    assert!(!tv.mute(Some(true)).unwrap());
    assert_eq!(b.sent(), std::slice::from_ref(&system_ask));
    // The Audio System gone quiet, the TV answering: the TV, asked first after.
    b.set(|f| {
        f.audio = Some(25);
        f.system = None;
    });
    assert_eq!(tv.audio().unwrap().from, AudioFrom::Tv);
    assert_eq!(b.sent(), [system_ask, tv_ask.clone()]);
    tv.audio().unwrap();
    assert_eq!(b.sent(), [tv_ask]);
}

#[test]
fn a_tv_watched_says_each_change() {
    let b = bus();
    let tv = Tv::on_bus(b.clone());
    let (tx, rx) = mpsc::channel();
    let w = tv.watch(Duration::from_secs(3600), move |s| {
        let _ = tx.send(s.clone());
    });
    let wait = Duration::from_secs(10);
    let first = rx.recv_timeout(wait).unwrap();
    assert_eq!(first.power, Ok(Power::Standby));
    assert_eq!(first.audio.map(|a| a.volume), Some(Some(30)));
    // Asked again with nothing changed: nothing said.
    w.now();
    assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
    tv.on(false).unwrap();
    b.set(|f| f.power = Some(0));
    w.now();
    assert_eq!(rx.recv_timeout(wait).unwrap().power, Ok(Power::On));
    b.set(|f| f.audio = None);
    w.now();
    assert_eq!(rx.recv_timeout(wait).unwrap().audio, None);
    drop(w);
    assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
}

#[test]
fn a_tv_opened() {
    for name in ["", "a name far too long", "né"] {
        assert!(
            Tv::open_as(Which::Auto, name)
                .err()
                .unwrap()
                .contains("name")
        );
    }
    // A device that isn't there (on a system without HDMI-CEC: none at all).
    let e = Tv::open(Which::Device("/dev/cec-none".into()))
        .err()
        .unwrap();
    assert!(e.contains("cec-none") || e == NO_CEC, "{e}");
}

#[test]
fn connectors_match_the_desktops_names() {
    for s in ["HDMI-A-1", "HDMI-1", "HDMI1", "hdmi-a-1"] {
        assert!(same_connector("HDMI-A-1", s), "{s}");
    }
    assert!(same_connector("DP-2", "DP2"));
    for s in ["HDMI-A-2", "HDMI-2", "DP-1", "eDP-1", ""] {
        assert!(!same_connector("HDMI-A-1", s), "{s}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn the_kernels_sizes_and_numbers() {
    use super::linux::*;
    assert_eq!(size_of::<Msg>(), 56);
    assert_eq!(size_of::<Caps>(), 76);
    assert_eq!(size_of::<LogAddrs>(), 92);
    assert_eq!(size_of::<ConnectorInfo>(), 68);
    assert_eq!(TRANSMIT, 0xc038_6105);
    assert_eq!(G_CAPS, 0xc04c_6100);
    assert_eq!(G_PHYS_ADDR, 0x8002_6101);
    assert_eq!(G_LOG_ADDRS, 0x805c_6103);
    assert_eq!(S_LOG_ADDRS, 0xc05c_6104);
    assert_eq!(G_CONNECTOR_INFO, 0x8044_610a);
}
