//! A name for this machine's steady clock (`idn_open_protocol::ptp::mono_ns`), the same in
//! every program on the machine and no other machine's: two programs that find the same
//! name read the same clock.
//!
//! - Linux: the kernel's word for this start of the machine. The clock is
//!   `CLOCK_MONOTONIC`: one for all programs, standing still while the machine sleeps.
//! - macOS: the system's word for this start (`kern.bootsessionuuid`).
//! - Windows: the machine's id as Windows' setup made it, the computer's name in force and
//!   the mainboard's id. Copies of one disk share the first; the others tell those apart.
//!   The clock is the performance counter: one for all programs, running on while the
//!   machine sleeps. Windows gives no word for this start that every account may read, so
//!   the name stays over a restart while the clock begins again: to another machine that
//!   is a jump of the numbers, as when a card loses frames.
//!
//! Where nothing is found there is no name, and each program's clock is its own.

/// The name. Reads files or the registry: not for a sound thread.
pub fn clock_mark() -> Option<u64> {
    let parts = parts()?;
    let parts: Vec<&[u8]> = parts.iter().map(Vec::as_slice).collect();
    Some(mark(&parts))
}

/// A word for `parts` (FNV-1a: a name, not a secret), a zero between two of them.
fn mark(parts: &[&[u8]]) -> u64 {
    let step = |h: u64, b: u8| (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01B3);
    let mut h = 0xCBF2_9CE4_8422_2325u64;
    for (i, part) in parts.iter().enumerate() {
        if i > 0 {
            h = step(h, 0);
        }
        h = part.iter().fold(h, |h, b| step(h, *b));
    }
    h
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn parts() -> Option<Vec<Vec<u8>>> {
    let id = std::fs::read("/proc/sys/kernel/random/boot_id").ok()?;
    (id.len() >= 16).then(|| vec![id])
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
fn parts() -> Option<Vec<Vec<u8>>> {
    let mut id = [0u8; 64];
    let mut len: libc::size_t = id.len();
    // SAFETY: a NUL-ended name; a buffer of our own with its length; nothing is set.
    let r = unsafe {
        libc::sysctlbyname(
            c"kern.bootsessionuuid".as_ptr(),
            id.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    let id: Vec<u8> = id.iter().copied().take(len).filter(|b| *b != 0).collect();
    (r == 0 && id.len() >= 16).then(|| vec![id])
}

#[cfg(windows)]
fn parts() -> Option<Vec<Vec<u8>>> {
    use crate::win::reg_sz;
    use windows_sys::Win32::System::Registry::HKEY_LOCAL_MACHINE;
    let id = reg_sz(
        HKEY_LOCAL_MACHINE,
        r"SOFTWARE\Microsoft\Cryptography",
        "MachineGuid",
    )?;
    // (The name in force: one just changed counts from the next start.)
    let name = reg_sz(
        HKEY_LOCAL_MACHINE,
        r"SYSTEM\CurrentControlSet\Control\ComputerName\ActiveComputerName",
        "ComputerName",
    );
    let board = firmware().as_deref().and_then(board_id);
    Some(vec![
        id.into_bytes(),
        name.unwrap_or_default().into_bytes(),
        board.map_or_else(Vec::new, Vec::from),
    ])
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios",
    windows
)))]
fn parts() -> Option<Vec<Vec<u8>>> {
    None
}

/// The firmware's tables (SMBIOS), as Windows gives them to any account.
#[cfg(windows)]
fn firmware() -> Option<Vec<u8>> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetSystemFirmwareTable(provider: u32, table: u32, buffer: *mut u8, size: u32) -> u32;
    }
    const RSMB: u32 = u32::from_be_bytes(*b"RSMB");
    // SAFETY: no buffer and a size of 0: only the size needed is asked for.
    let size = unsafe { GetSystemFirmwareTable(RSMB, 0, std::ptr::null_mut(), 0) };
    if size == 0 || size > 1 << 20 {
        return None;
    }
    let mut raw = vec![0u8; size as usize];
    // SAFETY: a buffer of our own with its length.
    let got = unsafe { GetSystemFirmwareTable(RSMB, 0, raw.as_mut_ptr(), size) };
    if got == 0 || got > size {
        return None;
    }
    raw.truncate(got as usize);
    Some(raw)
}

/// The mainboard's id in `raw`, the firmware's tables after Windows' 8 bytes about them:
/// each a kind, its length, its fields, then its strings up to two zeros. The id is in the
/// table of kind 1. `None` where there is none, or one never filled in (all 0 or all 1).
#[cfg(any(windows, test))]
fn board_id(raw: &[u8]) -> Option<[u8; 16]> {
    let mut rest = raw.get(8..)?;
    loop {
        let (kind, len) = (*rest.first()?, usize::from(*rest.get(1)?));
        if len < 4 {
            return None;
        }
        if kind == 1 {
            let id: [u8; 16] = rest.get(..len)?.get(8..24)?.try_into().ok()?;
            return (id != [0; 16] && id != [0xFF; 16]).then_some(id);
        }
        let strings = rest.get(len..)?;
        let end = strings.windows(2).position(|two| two == [0, 0])?;
        rest = strings.get(end + 2..)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The same parts give the same name; any other part, or the same bytes parted
    /// otherwise, another one.
    #[test]
    fn a_name_is_of_all_its_parts() {
        let of = |a: &str, b: &str, c: &str| mark(&[a.as_bytes(), b.as_bytes(), c.as_bytes()]);
        let one = of("id", "DESK", "board");
        assert_eq!(one, of("id", "DESK", "board"));
        // (Copies of one disk: another name, or another board.)
        assert_ne!(one, of("id", "STAGE", "board"));
        assert_ne!(one, of("id", "DESK", "other"));
        assert_ne!(one, of("id", "DESKb", "oard"));
        assert_ne!(one, of("id", "DESK", ""));
    }

    /// Asked again, the name is the same, where there is one.
    #[test]
    fn the_name_stays() {
        assert_eq!(clock_mark(), clock_mark());
    }

    /// The board's id is found behind other tables and their strings; none is read from
    /// tables cut short, or where it was never filled in.
    #[test]
    fn the_boards_id_is_found() {
        let id: [u8; 16] = std::array::from_fn(|i| i as u8 + 1);
        let table = |id: [u8; 16]| {
            let mut raw = vec![0u8; 8];
            // A table of another kind, with two strings.
            raw.extend_from_slice(&[0, 6, 0, 0, 1, 2]);
            raw.extend_from_slice(b"maker\0version\0\0");
            // One with no strings: two zeros all the same.
            raw.extend_from_slice(&[4, 4, 1, 0, 0, 0]);
            raw.extend_from_slice(&[1, 27, 2, 0, 1, 2, 3, 4]);
            raw.extend_from_slice(&id);
            raw.extend_from_slice(&[6, 0, 0, 0, 0]);
            raw
        };
        let raw = table(id);
        assert_eq!(board_id(&raw), Some(id));
        for cut in 0..raw.len() - 5 {
            assert_eq!(board_id(&raw[..cut]), None, "{cut}");
        }
        assert_eq!(board_id(&table([0; 16])), None);
        assert_eq!(board_id(&table([0xFF; 16])), None);
    }
}
