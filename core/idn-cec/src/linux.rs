//! Linux's CEC framework (`/dev/cecN`, `linux/cec.h`): the adapters and their ioctls.

use crate::{Bus, Found, NO_PHYS, REFUSED, same_connector};
use std::fs::File;
use std::os::fd::AsRawFd as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// `struct cec_msg`.
#[repr(C)]
#[derive(Default)]
pub(crate) struct Msg {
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
pub(crate) struct Caps {
    pub driver: [u8; 32],
    pub name: [u8; 32],
    pub available_log_addrs: u32,
    pub capabilities: u32,
    pub version: u32,
}

/// `struct cec_log_addrs`.
#[repr(C)]
pub(crate) struct LogAddrs {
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
pub(crate) struct ConnectorInfo {
    pub kind: u32,
    pub raw: [u32; 16],
}

/// `_IOC` for the CEC ioctls (type `a`).
pub(crate) const fn ioc(dir: u32, nr: u32, size: usize) -> libc::c_ulong {
    ((dir << 30) | ((size as u32) << 16) | ((b'a' as u32) << 8) | nr) as libc::c_ulong
}
pub(crate) const W: u32 = 1;
pub(crate) const R: u32 = 2;
pub(crate) const G_CAPS: libc::c_ulong = ioc(R | W, 0, size_of::<Caps>());
pub(crate) const G_PHYS_ADDR: libc::c_ulong = ioc(R, 1, size_of::<u16>());
pub(crate) const G_LOG_ADDRS: libc::c_ulong = ioc(R, 3, size_of::<LogAddrs>());
pub(crate) const S_LOG_ADDRS: libc::c_ulong = ioc(R | W, 4, size_of::<LogAddrs>());
pub(crate) const TRANSMIT: libc::c_ulong = ioc(R | W, 5, size_of::<Msg>());
pub(crate) const G_CONNECTOR_INFO: libc::c_ulong = ioc(R, 10, size_of::<ConnectorInfo>());

pub(crate) const CAP_LOG_ADDRS: u32 = 1 << 1;
pub(crate) const CAP_CONNECTOR_INFO: u32 = 1 << 8;
pub(crate) const CONNECTOR_DRM: u32 = 1;
pub(crate) const TX_OK: u8 = 1;
pub(crate) const TX_NACK: u8 = 1 << 2;
pub(crate) const TX_MAX_RETRIES: u8 = 1 << 5;
pub(crate) const RX_OK: u8 = 1;
pub(crate) const RX_FEATURE_ABORT: u8 = 1 << 2;
pub(crate) const LOG_ADDR_INVALID: u8 = 0xff;
pub(crate) const VERSION_1_4: u8 = 5;
pub(crate) const VENDOR_NONE: u32 = 0xffff_ffff;
pub(crate) const FL_ALLOW_UNREG_FALLBACK: u32 = 1;
pub(crate) const TYPE_PLAYBACK: u8 = 3;
pub(crate) const PRIM_PLAYBACK: u8 = 4;
pub(crate) const ALL_PLAYBACK: u8 = 0x10;

/// One `/dev/cecN`.
pub struct Adapter {
    f: File,
    path: PathBuf,
    /// The name a TV shows for this machine, where this claims its address.
    name: String,
    /// The kernel said the device is no more (unplugged): this one never answers again.
    gone: AtomicBool,
}

impl Adapter {
    /// `path` opened; `name`: what a TV shows for this machine when this claims the
    /// adapter's address (its first 14 bytes).
    pub fn open(path: &Path, name: &str) -> Result<Adapter, String> {
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::PermissionDenied {
                    format!(
                        "{}: {e} (the program's user needs the video group)",
                        path.display()
                    )
                } else {
                    format!("{}: {e}", path.display())
                }
            })?;
        Ok(Adapter {
            f,
            path: path.to_owned(),
            name: name.to_owned(),
            gone: AtomicBool::new(false),
        })
    }

    /// `req` on the adapter with `arg`.
    fn ioctl<T>(&self, req: libc::c_ulong, arg: &mut T, what: &str) -> Result<(), String> {
        // SAFETY: `arg` is the `#[repr(C)]` struct `req` names (its size is in `req`),
        // borrowed for the call only.
        let r = unsafe { libc::ioctl(self.f.as_raw_fd(), req as _, arg as *mut T) };
        if r < 0 {
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() == Some(libc::ENODEV) {
                self.gone.store(true, Ordering::Relaxed);
            }
            return Err(format!("{}: {what}: {e}", self.path.display()));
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

/// How the message `m` went, from the kernel's status bits once it was sent: taken by its
/// receiver and, where a `reply` was asked for, answered.
pub(crate) fn outcome(m: &Msg, reply: bool) -> Result<(), String> {
    if m.tx_status & TX_OK == 0 {
        return Err(if m.tx_status & (TX_NACK | TX_MAX_RETRIES) != 0 {
            "the TV didn't answer (off at the wall, or its HDMI-CEC turned off in its \
             menu)"
                .into()
        } else {
            format!("sending failed (status {:#04x})", m.tx_status)
        });
    }
    if reply {
        if m.rx_status & RX_FEATURE_ABORT != 0 {
            return Err(REFUSED.into());
        }
        if m.rx_status & RX_OK == 0 {
            return Err("the TV didn't answer in time".into());
        }
    }
    Ok(())
}

impl Bus for Adapter {
    fn gone(&self) -> bool {
        self.gone.load(Ordering::Relaxed)
    }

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
        let name = self.name.as_bytes();
        let n = name.len().min(14);
        l.osd_name[..n].copy_from_slice(&name[..n]);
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
        outcome(&m, reply.is_some())?;
        Ok(m.msg[..(m.len as usize).min(16)].to_vec())
    }
}

impl Adapter {
    /// What it says of itself, nothing claimed.
    pub fn info(&mut self) -> crate::AdapterInfo {
        let name = self.caps().ok().map_or(String::new(), |c| {
            let n = c.name.iter().position(|b| *b == 0).unwrap_or(c.name.len());
            String::from_utf8_lossy(&c.name[..n]).into_owned()
        });
        // SAFETY: as in `caps`.
        let mut l: LogAddrs = unsafe { std::mem::zeroed() };
        let claimed =
            self.ioctl(G_LOG_ADDRS, &mut l, "logical addresses").is_ok() && l.num_log_addrs > 0;
        crate::AdapterInfo {
            device: self.path.clone(),
            name,
            connector: self.connector().and_then(|(card, id)| drm_name(card, id)),
            physical_address: self.phys().ok().filter(|p| *p != NO_PHYS),
            claimed,
        }
    }
}

/// The machine's adapters, in order.
pub fn paths() -> Vec<PathBuf> {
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

/// The adapter of the TV on screen connector `screen` (`HDMI-A-1`, or the desktop's name
/// for it): the one that says it is on it; else, with `only_screen`, the machine's only
/// one where it can't say its connector.
pub fn adapter_on(screen: &str, only_screen: bool) -> Found {
    let all = paths();
    if all.is_empty() {
        return Found::None;
    }
    let mut unsaid = Vec::new();
    let mut failed = None;
    for p in &all {
        match Adapter::open(p, "") {
            Ok(a) => match a.connector() {
                Some((card, id)) => {
                    if drm_name(card, id).is_some_and(|n| same_connector(&n, screen)) {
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
    if only_screen && all.len() == 1 && unsaid.len() == 1 {
        return Found::At(unsaid.remove(0));
    }
    Found::NotThis(all)
}
