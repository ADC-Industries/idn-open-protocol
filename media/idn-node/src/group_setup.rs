//! `idn-node group-setup` and `group-remove` (Windows, as administrator; the installer
//! runs them): the local group `idn`, whose members' programs share `machine/1` rings
//! through memory (idn-extensions.md §E.26), made when missing with the user signed in at
//! the console added, and removed on uninstall only when made here. Linux: `idn-node
//! install` makes the group (it is the Node's socket group too).
// Windows' NERR_* names, matched as they are.
#![allow(non_upper_case_globals)]

/// The group's name (as `idn-node service install` makes it on Linux).
#[cfg_attr(not(windows), allow(dead_code))]
const GROUP: &str = "idn";

/// The installer's registry key, where whether this made the group is kept.
#[cfg(windows)]
const REG_KEY: &str = r"Software\ADC Industries\IDN";
/// Its value: 1 when `group-setup` made the group.
#[cfg(windows)]
const REG_MADE: &str = "GroupMade";

#[cfg(not(windows))]
pub fn setup() -> std::io::Result<()> {
    println!("Nothing to do here: `idn-node service install` makes the {GROUP} group.");
    Ok(())
}

#[cfg(not(windows))]
pub fn remove() -> std::io::Result<()> {
    println!("Nothing to do here: the {GROUP} group stays with the system's accounts.");
    Ok(())
}

#[cfg(windows)]
pub use win::{remove, setup};

#[cfg(windows)]
mod win {
    use super::{GROUP, REG_KEY, REG_MADE};
    use idn_common::win::{reg_dword, wide};
    use std::io;
    use windows_sys::Win32::Foundation::{
        ERROR_ALIAS_EXISTS, ERROR_MEMBER_IN_ALIAS, ERROR_NO_SUCH_ALIAS, ERROR_NO_SUCH_MEMBER,
    };
    use windows_sys::Win32::NetworkManagement::NetManagement::{
        LOCALGROUP_INFO_1, LOCALGROUP_MEMBERS_INFO_3, NERR_GroupExists, NERR_GroupNotFound,
        NERR_Success, NetLocalGroupAdd, NetLocalGroupAddMembers, NetLocalGroupDel,
    };
    use windows_sys::Win32::System::Registry::{
        HKEY_LOCAL_MACHINE, REG_DWORD, RegDeleteKeyValueW, RegSetKeyValueW,
    };
    use windows_sys::Win32::System::RemoteDesktop::{
        WTS_CURRENT_SERVER_HANDLE, WTS_INFO_CLASS, WTSDomainName, WTSFreeMemory,
        WTSGetActiveConsoleSessionId, WTSQuerySessionInformationW, WTSUserName,
    };

    /// A NetManagement result as an error, with what was being done.
    fn net_error(code: u32, what: &str) -> io::Error {
        let e = io::Error::from_raw_os_error(code as i32);
        io::Error::new(e.kind(), format!("{what}: {e} (code {code})"))
    }

    /// A string about session `id` (its user's name or domain); empty when there is none.
    fn session_string(id: u32, class: WTS_INFO_CLASS) -> String {
        let mut buf: *mut u16 = std::ptr::null_mut();
        let mut bytes = 0u32;
        // SAFETY: the call allocates `buf` (a NUL-terminated string of `bytes` bytes),
        // freed below.
        let ok = unsafe {
            WTSQuerySessionInformationW(WTS_CURRENT_SERVER_HANDLE, id, class, &mut buf, &mut bytes)
        } != 0;
        if !ok || buf.is_null() {
            return String::new();
        }
        // SAFETY: `bytes / 2` characters written by the call, then freed once.
        let s = unsafe {
            let s = std::slice::from_raw_parts(buf, bytes as usize / 2);
            let s = String::from_utf16_lossy(s.split(|&c| c == 0).next().unwrap_or(&[]));
            WTSFreeMemory(buf.cast());
            s
        };
        s.trim().to_owned()
    }

    /// The account signed in at the console, as `DOMAIN\NAME` (a local account under the
    /// computer's name; Microsoft Entra ID's as `AzureAD\NAME`, which Windows reports as
    /// its domain); none when nobody is.
    fn console_user() -> Option<String> {
        // SAFETY: no arguments.
        let id = unsafe { WTSGetActiveConsoleSessionId() };
        if id == u32::MAX {
            return None;
        }
        let user = session_string(id, WTSUserName);
        if user.is_empty() {
            return None;
        }
        let domain = session_string(id, WTSDomainName);
        Some(if domain.is_empty() {
            user
        } else {
            format!("{domain}\\{user}")
        })
    }

    /// The group made when missing (and that recorded); true when made now.
    fn make_group() -> io::Result<bool> {
        let name = wide(GROUP);
        let comment = wide(
            "IDN: programs of these users share pictures and sound through memory on this computer",
        );
        let info = LOCALGROUP_INFO_1 {
            lgrpi1_name: name.as_ptr() as *mut u16,
            lgrpi1_comment: comment.as_ptr() as *mut u16,
        };
        let mut parm = 0u32;
        // SAFETY: level 1 with its structure, whose strings outlive the call.
        let r = unsafe {
            NetLocalGroupAdd(
                std::ptr::null(),
                1,
                &info as *const LOCALGROUP_INFO_1 as *const u8,
                &mut parm,
            )
        };
        match r {
            NERR_Success => {
                let one = 1u32;
                let (k, v) = (wide(REG_KEY), wide(REG_MADE));
                // SAFETY: names ending in a 0 and a DWORD's 4 bytes.
                let w = unsafe {
                    RegSetKeyValueW(
                        HKEY_LOCAL_MACHINE,
                        k.as_ptr(),
                        v.as_ptr(),
                        REG_DWORD,
                        (&one as *const u32).cast(),
                        4,
                    )
                };
                if w != 0 {
                    eprintln!(
                        "idn-node: couldn't record that the group was made here ({}): uninstalling will leave it",
                        io::Error::from_raw_os_error(w as i32)
                    );
                }
                Ok(true)
            }
            ERROR_ALIAS_EXISTS | NERR_GroupExists => Ok(false),
            e => Err(net_error(e, &format!("making the local group {GROUP}"))),
        }
    }

    /// Account `who` (`DOMAIN\NAME`) added to the group; false when it was in already.
    fn add_member(who: &str) -> io::Result<bool> {
        let (group, w) = (wide(GROUP), wide(who));
        let member = LOCALGROUP_MEMBERS_INFO_3 {
            lgrmi3_domainandname: w.as_ptr() as *mut u16,
        };
        // SAFETY: level 3, one entry, whose string outlives the call.
        let r = unsafe {
            NetLocalGroupAddMembers(
                std::ptr::null(),
                group.as_ptr(),
                3,
                &member as *const LOCALGROUP_MEMBERS_INFO_3 as *const u8,
                1,
            )
        };
        match r {
            NERR_Success => Ok(true),
            ERROR_MEMBER_IN_ALIAS => Ok(false),
            ERROR_NO_SUCH_MEMBER => Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "Windows doesn't know the account {who}: add it by hand with \
                     net localgroup {GROUP} NAME /add"
                ),
            )),
            e => Err(net_error(e, &format!("adding {who} to the group {GROUP}"))),
        }
    }

    pub fn setup() -> io::Result<()> {
        if make_group()? {
            println!("Made the local group {GROUP}.");
        } else {
            println!("The local group {GROUP} is there already.");
        }
        match console_user() {
            Some(who) => {
                if add_member(&who)? {
                    println!("Added {who} to {GROUP}: sign out and in again to share memory.");
                } else {
                    println!("{who} is in {GROUP} already.");
                }
            }
            None => println!(
                "Nobody is signed in at the console: add users with net localgroup {GROUP} NAME /add."
            ),
        }
        Ok(())
    }

    pub fn remove() -> io::Result<()> {
        if reg_dword(HKEY_LOCAL_MACHINE, REG_KEY, REG_MADE) != Some(1) {
            println!("The local group {GROUP} stays (not made by the installer).");
            return Ok(());
        }
        let group = wide(GROUP);
        // SAFETY: a name ending in a 0.
        match unsafe { NetLocalGroupDel(std::ptr::null(), group.as_ptr()) } {
            NERR_Success => println!("Removed the local group {GROUP}."),
            NERR_GroupNotFound | ERROR_NO_SUCH_ALIAS => {
                println!("The local group {GROUP} is gone already.")
            }
            e => return Err(net_error(e, &format!("removing the local group {GROUP}"))),
        }
        let (k, v) = (wide(REG_KEY), wide(REG_MADE));
        // SAFETY: names ending in a 0.
        unsafe { RegDeleteKeyValueW(HKEY_LOCAL_MACHINE, k.as_ptr(), v.as_ptr()) };
        Ok(())
    }
}
