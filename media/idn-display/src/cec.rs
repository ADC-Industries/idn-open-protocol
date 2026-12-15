//! The screens' TVs over HDMI-CEC (idn-display.md §D.8.11), by Linux's CEC framework
//! (`/dev/cecN`: a graphics card's own adapter, or a USB one): on, the input switched to
//! this machine, standby, and the TV's power. The messages are the same on every bus
//! ([`Bus`]); the adapters are Linux's.

#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use idn_display_service::{TvAsk, TvPower};

/// The TV's logical address, and every device's (a broadcast).
const TV: u8 = 0;
const BROADCAST: u8 = 15;
/// Opcodes: the TV on and showing; this machine the source it shows; standby; the
/// power asked, and its answer.
const IMAGE_VIEW_ON: u8 = 0x04;
const ACTIVE_SOURCE: u8 = 0x82;
const STANDBY: u8 = 0x36;
const GIVE_DEVICE_POWER_STATUS: u8 = 0x8f;
const REPORT_POWER_STATUS: u8 = 0x90;
/// No physical address: nothing (on) at the other end of the cable.
pub const NO_PHYS: u16 = 0xffff;

/// One adapter, as the messages need it.
pub trait Bus {
    /// This machine's place on the cable as the TV sees it ([`NO_PHYS`]: no TV there).
    fn phys(&mut self) -> Result<u16, String>;
    /// This machine's logical address on the bus (one claimed as a player where the
    /// adapter has none); 15: unregistered.
    fn own(&mut self) -> Result<u8, String>;
    /// `msg` sent and taken by its receiver; with `reply`, the receiver's answer of that
    /// opcode (its bytes, the header first).
    fn send(&mut self, msg: &[u8], reply: Option<u8>) -> Result<Vec<u8>, String>;
}

/// `bus`'s address checked and this machine's address on it.
fn ready(bus: &mut dyn Bus) -> Result<u8, String> {
    if bus.phys()? == NO_PHYS {
        return Err("no TV on this output (none plugged in, or it's off at the wall)".into());
    }
    bus.own()
}

/// The TV asked `ask`.
pub fn ask(bus: &mut dyn Bus, ask: TvAsk) -> Result<(), String> {
    let me = ready(bus)?;
    match ask {
        TvAsk::Standby => {
            bus.send(&[me << 4 | TV, STANDBY], None)?;
        }
        TvAsk::On | TvAsk::Input => {
            bus.send(&[me << 4 | TV, IMAGE_VIEW_ON], None)?;
            if ask == TvAsk::Input {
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
        }
    }
    Ok(())
}

/// The TV's power, as it says it.
pub fn power(bus: &mut dyn Bus) -> Result<TvPower, String> {
    let me = ready(bus)?;
    let r = bus.send(
        &[me << 4 | TV, GIVE_DEVICE_POWER_STATUS],
        Some(REPORT_POWER_STATUS),
    )?;
    match r.get(2) {
        Some(0) => Ok(TvPower::On),
        Some(1) => Ok(TvPower::Standby),
        Some(2) => Ok(TvPower::TurningOn),
        Some(3) => Ok(TvPower::TurningOff),
        _ => Err(format!("the TV's power answer {r:02x?} isn't one known")),
    }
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
    NotThis(Vec<std::path::PathBuf>),
    At(std::path::PathBuf),
    Err(String),
}

#[cfg(target_os = "linux")]
pub use linux::{Adapter, adapter_for};

#[cfg(target_os = "linux")]
mod linux {
    use super::{Bus, Found, NO_PHYS, same_connector};
    use idn_display_service::TvAt;
    use std::fs::File;
    use std::os::fd::AsRawFd as _;
    use std::path::{Path, PathBuf};

    /// `struct cec_msg`.
    #[repr(C)]
    #[derive(Default)]
    pub(super) struct Msg {
        pub tx_ts: u64,
        pub rx_ts: u64,
        pub len: u32,
        pub timeout: u32,
        pub sequence: u32,
        pub flags: u32,
        pub msg: [u8; 16],
        pub reply: u8,
        pub rx_status: u8,
        pub tx_status: u8,
        pub tx_arb_lost_cnt: u8,
        pub tx_nack_cnt: u8,
        pub tx_low_drive_cnt: u8,
        pub tx_error_cnt: u8,
    }

    /// `struct cec_caps`.
    #[repr(C)]
    pub(super) struct Caps {
        pub driver: [u8; 32],
        pub name: [u8; 32],
        pub available_log_addrs: u32,
        pub capabilities: u32,
        pub version: u32,
    }

    /// `struct cec_log_addrs`.
    #[repr(C)]
    pub(super) struct LogAddrs {
        pub log_addr: [u8; 4],
        pub log_addr_mask: u16,
        pub cec_version: u8,
        pub num_log_addrs: u8,
        pub vendor_id: u32,
        pub flags: u32,
        pub osd_name: [u8; 15],
        pub primary_device_type: [u8; 4],
        pub log_addr_type: [u8; 4],
        pub all_device_types: [u8; 4],
        pub features: [[u8; 12]; 4],
    }

    /// `struct cec_connector_info`: its type, and for a DRM connector its card and id.
    #[repr(C)]
    pub(super) struct ConnectorInfo {
        pub kind: u32,
        pub raw: [u32; 16],
    }

    /// `_IOC` for the CEC ioctls (type `a`).
    const fn ioc(dir: u32, nr: u32, size: usize) -> libc::c_ulong {
        ((dir << 30) | ((size as u32) << 16) | ((b'a' as u32) << 8) | nr) as libc::c_ulong
    }
    const W: u32 = 1;
    const R: u32 = 2;
    pub(super) const G_CAPS: libc::c_ulong = ioc(R | W, 0, size_of::<Caps>());
    pub(super) const G_PHYS_ADDR: libc::c_ulong = ioc(R, 1, size_of::<u16>());
    pub(super) const G_LOG_ADDRS: libc::c_ulong = ioc(R, 3, size_of::<LogAddrs>());
    pub(super) const S_LOG_ADDRS: libc::c_ulong = ioc(R | W, 4, size_of::<LogAddrs>());
    pub(super) const TRANSMIT: libc::c_ulong = ioc(R | W, 5, size_of::<Msg>());
    pub(super) const G_CONNECTOR_INFO: libc::c_ulong = ioc(R, 10, size_of::<ConnectorInfo>());

    const CAP_LOG_ADDRS: u32 = 1 << 1;
    const CAP_CONNECTOR_INFO: u32 = 1 << 8;
    const CONNECTOR_DRM: u32 = 1;
    const TX_OK: u8 = 1;
    const TX_NACK: u8 = 1 << 2;
    const TX_MAX_RETRIES: u8 = 1 << 5;
    const RX_OK: u8 = 1;
    const RX_FEATURE_ABORT: u8 = 1 << 2;
    const LOG_ADDR_INVALID: u8 = 0xff;
    const VERSION_1_4: u8 = 5;
    const VENDOR_NONE: u32 = 0xffff_ffff;
    const FL_ALLOW_UNREG_FALLBACK: u32 = 1;
    const TYPE_PLAYBACK: u8 = 3;
    const PRIM_PLAYBACK: u8 = 4;
    const ALL_PLAYBACK: u8 = 0x10;
    /// The name a TV shows for this machine.
    const OSD_NAME: &[u8] = b"IDN Display";

    /// One `/dev/cecN`.
    pub struct Adapter {
        f: File,
        path: PathBuf,
    }

    impl Adapter {
        pub fn open(path: &Path) -> Result<Adapter, String> {
            let f = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)
                .map_err(|e| {
                    if e.kind() == std::io::ErrorKind::PermissionDenied {
                        format!(
                            "{}: {e} (the service's user needs the video group)",
                            path.display()
                        )
                    } else {
                        format!("{}: {e}", path.display())
                    }
                })?;
            Ok(Adapter {
                f,
                path: path.to_owned(),
            })
        }

        /// `req` on the adapter with `arg`.
        fn ioctl<T>(&self, req: libc::c_ulong, arg: &mut T, what: &str) -> Result<(), String> {
            // SAFETY: `arg` is the `#[repr(C)]` struct `req` names (its size is in `req`),
            // borrowed for the call only.
            let r = unsafe { libc::ioctl(self.f.as_raw_fd(), req as _, arg as *mut T) };
            if r < 0 {
                return Err(format!(
                    "{}: {what}: {}",
                    self.path.display(),
                    std::io::Error::last_os_error()
                ));
            }
            Ok(())
        }

        fn caps(&self) -> Result<Caps, String> {
            // SAFETY: plain integers and byte arrays: all zeroes is a value.
            let mut c: Caps = unsafe { std::mem::zeroed() };
            self.ioctl(G_CAPS, &mut c, "capabilities")?;
            Ok(c)
        }

        /// The DRM connector it is on (card, connector id), if it says.
        pub fn connector(&self) -> Option<(u32, u32)> {
            if self.caps().ok()?.capabilities & CAP_CONNECTOR_INFO == 0 {
                return None;
            }
            let mut c = ConnectorInfo {
                kind: 0,
                raw: [0; 16],
            };
            self.ioctl(G_CONNECTOR_INFO, &mut c, "connector").ok()?;
            (c.kind == CONNECTOR_DRM).then_some((c.raw[0], c.raw[1]))
        }
    }

    impl Bus for Adapter {
        fn phys(&mut self) -> Result<u16, String> {
            let mut pa = NO_PHYS;
            self.ioctl(G_PHYS_ADDR, &mut pa, "physical address")?;
            Ok(pa)
        }

        fn own(&mut self) -> Result<u8, String> {
            // SAFETY: as in `caps`.
            let mut l: LogAddrs = unsafe { std::mem::zeroed() };
            self.ioctl(G_LOG_ADDRS, &mut l, "logical addresses")?;
            if l.num_log_addrs > 0 {
                // Configured (by us before, or by whoever looks after the adapter).
                return Ok(match l.log_addr[0] {
                    LOG_ADDR_INVALID => 15,
                    a => a,
                });
            }
            if self.caps()?.capabilities & CAP_LOG_ADDRS == 0 {
                return Ok(15);
            }
            // SAFETY: as in `caps`.
            let mut l: LogAddrs = unsafe { std::mem::zeroed() };
            l.num_log_addrs = 1;
            l.cec_version = VERSION_1_4;
            l.vendor_id = VENDOR_NONE;
            l.flags = FL_ALLOW_UNREG_FALLBACK;
            l.osd_name[..OSD_NAME.len()].copy_from_slice(OSD_NAME);
            l.primary_device_type[0] = PRIM_PLAYBACK;
            l.log_addr_type[0] = TYPE_PLAYBACK;
            l.all_device_types[0] = ALL_PLAYBACK;
            // (Waits while the address is claimed on the bus.)
            self.ioctl(S_LOG_ADDRS, &mut l, "claiming an address")?;
            Ok(match l.log_addr[0] {
                LOG_ADDR_INVALID => 15,
                a => a,
            })
        }

        fn send(&mut self, msg: &[u8], reply: Option<u8>) -> Result<Vec<u8>, String> {
            let mut m = Msg {
                len: msg.len() as u32,
                reply: reply.unwrap_or(0),
                ..Default::default()
            };
            m.msg[..msg.len()].copy_from_slice(msg);
            self.ioctl(TRANSMIT, &mut m, "sending")?;
            if m.tx_status & TX_OK == 0 {
                return Err(if m.tx_status & (TX_NACK | TX_MAX_RETRIES) != 0 {
                    "the TV didn't answer (off at the wall, or its HDMI-CEC turned off in its \
                     menu)"
                        .into()
                } else {
                    format!("sending failed (status {:#04x})", m.tx_status)
                });
            }
            if reply.is_some() {
                if m.rx_status & RX_FEATURE_ABORT != 0 {
                    return Err("the TV doesn't say its power".into());
                }
                if m.rx_status & RX_OK == 0 {
                    return Err("the TV didn't answer in time".into());
                }
            }
            Ok(m.msg[..(m.len as usize).min(16)].to_vec())
        }
    }

    /// The machine's adapters, in order.
    fn adapters() -> Vec<PathBuf> {
        let mut l: Vec<PathBuf> = std::fs::read_dir("/dev")
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_str()
                    .and_then(|n| n.strip_prefix("cec"))
                    .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            })
            .map(|e| e.path())
            .collect();
        l.sort();
        l
    }

    /// The kernel's name of connector `id` of card `card` (`HDMI-A-1`).
    fn drm_name(card: u32, id: u32) -> Option<String> {
        let prefix = format!("card{card}-");
        std::fs::read_dir("/sys/class/drm")
            .ok()?
            .flatten()
            .find_map(|e| {
                let n = e.file_name().to_str()?.strip_prefix(&prefix)?.to_owned();
                let got = std::fs::read_to_string(e.path().join("connector_id")).ok()?;
                (got.trim().parse::<u32>().ok()? == id).then_some(n)
            })
    }

    /// The adapter `at`'s TV is reached by: its `cec` setting's device; else the one on
    /// its connector, or the machine's only one where it is the only screen and the
    /// adapter can't say its connector.
    pub fn adapter_for(at: &TvAt) -> Found {
        if !at.cec.is_empty() {
            return Found::At(at.cec.clone().into());
        }
        let all = adapters();
        if all.is_empty() {
            return Found::None;
        }
        let mut unsaid = Vec::new();
        let mut failed = None;
        for p in &all {
            match Adapter::open(p) {
                Ok(a) => match a.connector() {
                    Some((card, id)) => {
                        if drm_name(card, id).is_some_and(|n| same_connector(&n, &at.screen)) {
                            return Found::At(p.clone());
                        }
                    }
                    None => unsaid.push(p.clone()),
                },
                Err(e) => failed = Some(e),
            }
        }
        if let Some(e) = failed {
            return Found::Err(e);
        }
        if at.only_screen && all.len() == 1 && unsaid.len() == 1 {
            return Found::At(unsaid.remove(0));
        }
        Found::NotThis(all)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A bus that answers as told and keeps what was sent.
    struct FakeBus {
        phys: u16,
        own: u8,
        power: Option<u8>,
        sent: Vec<Vec<u8>>,
    }

    impl Bus for FakeBus {
        fn phys(&mut self) -> Result<u16, String> {
            Ok(self.phys)
        }
        fn own(&mut self) -> Result<u8, String> {
            Ok(self.own)
        }
        fn send(&mut self, msg: &[u8], reply: Option<u8>) -> Result<Vec<u8>, String> {
            self.sent.push(msg.to_vec());
            match reply {
                None => Ok(msg.to_vec()),
                Some(op) => {
                    let p = self.power.ok_or("the TV didn't answer in time")?;
                    Ok(vec![(msg[0] & 0xf) << 4 | msg[0] >> 4, op, p])
                }
            }
        }
    }

    fn bus() -> FakeBus {
        FakeBus {
            phys: 0x2100,
            own: 4,
            power: Some(1),
            sent: Vec::new(),
        }
    }

    #[test]
    fn the_messages_a_tv_is_sent() {
        let mut b = bus();
        ask(&mut b, TvAsk::On).unwrap();
        assert_eq!(b.sent, [vec![0x40, 0x04]]);
        let mut b = bus();
        ask(&mut b, TvAsk::Input).unwrap();
        assert_eq!(b.sent, [vec![0x40, 0x04], vec![0x4f, 0x82, 0x21, 0x00]]);
        let mut b = bus();
        ask(&mut b, TvAsk::Standby).unwrap();
        assert_eq!(b.sent, [vec![0x40, 0x36]]);
        // Its power, each answer.
        for (p, want) in [
            (0, TvPower::On),
            (1, TvPower::Standby),
            (2, TvPower::TurningOn),
            (3, TvPower::TurningOff),
        ] {
            let mut b = bus();
            b.power = Some(p);
            assert_eq!(power(&mut b).unwrap(), want);
            assert_eq!(b.sent, [vec![0x40, 0x8f]]);
        }
        let mut b = bus();
        b.power = Some(9);
        assert!(power(&mut b).is_err());
        b.power = None;
        assert!(power(&mut b).unwrap_err().contains("in time"));
        // Unregistered, it still asks (from address 15).
        let mut b = bus();
        b.own = 15;
        ask(&mut b, TvAsk::On).unwrap();
        assert_eq!(b.sent, [vec![0xf0, 0x04]]);
        // No TV on the cable: nothing sent.
        let mut b = bus();
        b.phys = NO_PHYS;
        assert!(ask(&mut b, TvAsk::On).unwrap_err().contains("no TV"));
        assert!(power(&mut b).is_err());
        assert!(b.sent.is_empty());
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
}
