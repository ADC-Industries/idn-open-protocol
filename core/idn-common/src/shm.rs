//! Shared memory between this machine's programs: a region one program makes under a
//! random name and others open by that name, mapped into each. The plugin host's audio
//! blocks (idn-mixer.md §M.6) and local IDN connections' pictures (idn-extensions.md §E.26)
//! go through one instead of a pipe or the network.
//!
//! A region made with [`Region::create_shared`] also goes to programs of other accounts
//! in the trusted group (`IDN_SHM_GROUP`, default `idn`; off: this account only), to read
//! and write as its maker's account does: a service account's program (a product
//! embedding the IDN Node) and the desktop user's (the OBS plugin) share an output's rings
//! that way, either one making them.
//!
//! Linux: anonymous memory (`memfd_create`), with no name in `/dev/shm` at all. The maker
//! hands it out through a socket of its own in the abstract namespace (no file either),
//! which checks the asker's account (`SO_PEERCRED`) and, for another account, its groups
//! (`SO_PEERGROUPS`) when this program is in the trusted group too. The kernel frees the
//! memory when the last program holding it ends, however it ends: a crash or a kill leaves
//! nothing behind (named regions of killed programs stayed, 374 MiB of them). Other Unix
//! (macOS): POSIX shared memory (`shm_open`), readable by this account only, its name
//! removed when the maker drops it. Windows: a named file mapping, gone when the last
//! handle closes, crash or not: in the session's namespace (`Local\`) for this account;
//! a shared one, when its maker is in the trusted group (a local group) or is SYSTEM (the
//! service), with an access list for SYSTEM, its maker's account and the group, named in
//! the global namespace when its maker may (a service) or else in its session's, which
//! the offer says ([`Namespace`]). One opened anywhere but this session's own namespace
//! is used only when its owner is SYSTEM, the Administrators, this account, or (when this
//! program is in the group or is SYSTEM) the group or one of its members: as Linux checks
//! the server's account.

use std::io;

#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
use libc::{shm_open, shm_unlink};

/// Android has no POSIX shared memory (bionic leaves `shm_open` out). IDN's programs don't
/// share pictures on one Android device, so a region is refused there (`ENOSYS`).
#[cfg(target_os = "android")]
unsafe fn shm_open(_: *const libc::c_char, _: libc::c_int, _: libc::mode_t) -> libc::c_int {
    // SAFETY: bionic's errno location for this thread.
    unsafe { *libc::__errno() = libc::ENOSYS };
    -1
}

#[cfg(target_os = "android")]
unsafe fn shm_unlink(_: *const libc::c_char) -> libc::c_int {
    -1
}

/// A mapped region.
pub struct Region {
    name: String,
    ptr: *mut u8,
    len: usize,
    owner: bool,
    #[cfg(windows)]
    handle: windows_sys::Win32::Foundation::HANDLE,
    /// Windows: the namespace its name is in.
    #[cfg(windows)]
    ns: Namespace,
}

/// Windows: the object namespace a region's name is in, as an offer names it (`ns`):
/// the global one (`Global\`, where a service makes shared regions), or a session's (that
/// session's `Local\`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Namespace {
    Global,
    Session(u32),
}

impl Namespace {
    /// As an offer carries it: `global`, or `session:N`.
    pub fn as_attr(&self) -> String {
        match self {
            Namespace::Global => "global".to_owned(),
            Namespace::Session(n) => format!("session:{n}"),
        }
    }

    /// An offer's `ns`; `None` for anything else.
    pub fn parse(s: &str) -> Option<Namespace> {
        match s {
            "global" => Some(Namespace::Global),
            _ => s
                .strip_prefix("session:")
                .and_then(|n| n.parse().ok())
                .map(Namespace::Session),
        }
    }
}

/// Windows: the full names to open region `name` by, in order, for a program in session
/// `own`: in its own session, `Local\NAME`; in another session `N`, `Session\N\NAME`
/// (the session's namespace as seen from any session); in the global namespace,
/// `Global\NAME`. Unsaid: this session's.
pub fn open_names(name: &str, ns: Option<Namespace>, own: u32) -> Vec<String> {
    match ns {
        Some(Namespace::Global) => vec![format!("Global\\{name}")],
        Some(Namespace::Session(n)) if n != own => vec![format!("Session\\{n}\\{name}")],
        _ => vec![format!("Local\\{name}")],
    }
}

/// The trusted group's name, from `IDN_SHM_GROUP`'s value: `idn` when unset, none for an
/// off word (this account only).
#[cfg_attr(not(any(target_os = "linux", windows, test)), allow(dead_code))]
pub(crate) fn group_name(v: Option<&str>) -> Option<String> {
    match v.map(str::trim) {
        None | Some("") => Some("idn".to_owned()),
        Some(v) if crate::switches::says_off(v) => None,
        Some(v) => Some(v.to_owned()),
    }
}

/// Windows: a shared region's access list, in SDDL: all access for SYSTEM, the maker's
/// account (`owner`) and the trusted group (`group`), nothing inherited and nobody else.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn shared_sddl(owner: &str, group: &str) -> String {
    format!("D:P(A;;GA;;;SY)(A;;GA;;;{owner})(A;;GA;;;{group})")
}

/// The SIDs of SYSTEM and of the Administrators group (the owner of what an elevated
/// program or the SYSTEM account makes).
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
const SYSTEM_SID: &str = "S-1-5-18";
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
const ADMINS_SID: &str = "S-1-5-32-544";

/// Windows: whether a mapping owned by SID `owner` is trusted by a program of account
/// `own`: SYSTEM, the Administrators (they could read any memory anyway) and this account
/// always; else, with a trusted group (`group`, the one this program is in), the group
/// itself or one of its members (`members`, its direct members' SIDs, asked only then).
/// The owner can't be anyone else's: Windows makes an object's owner the maker's account
/// or a group of its own it may give (Administrators), so an owner in the group is a
/// maker in the group. (A member through a nested group isn't seen: add accounts to the
/// group directly.)
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn owner_trusted(
    owner: &str,
    own: Option<&str>,
    group: Option<&str>,
    members: impl FnOnce() -> Vec<String>,
) -> bool {
    if owner == SYSTEM_SID || owner == ADMINS_SID || own == Some(owner) {
        return true;
    }
    let Some(g) = group else {
        return false;
    };
    owner == g || members().iter().any(|m| m == owner)
}

/// Whether `s` is a SID's text (`S-1-5-…`) and nothing else: it goes into SDDL.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn is_sid_text(s: &str) -> bool {
    s.len() > 4 && s.starts_with("S-1-") && s[2..].chars().all(|c| c.is_ascii_digit() || c == '-')
}

/// Linux: this process's regions, handed to other programs of its account (and, those
/// made to be shared, of the trusted group's) on request.
#[cfg(target_os = "linux")]
mod share {
    use crate::sync::LockOk as _;
    use std::collections::HashMap;
    use std::io::{self, Read};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    /// The server: its id (part of every region's name) and the items it hands out, each
    /// with whether the trusted group's other accounts may have it.
    pub(super) struct Server {
        pub(super) id: String,
        items: Mutex<HashMap<String, (RawFd, bool)>>,
    }

    /// Why a peer on a share socket is trusted.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum Trust {
        /// This account.
        Same,
        /// Another account, in the trusted group as this program is.
        Group,
    }

    /// This process's groups: its real and effective group and its supplementary ones.
    pub(super) fn own_groups() -> Vec<u32> {
        // SAFETY: no arguments.
        let mut out = unsafe { vec![libc::getgid(), libc::getegid()] };
        // SAFETY: a count query (no buffer), then a buffer of that many entries; the count
        // returned is how many were filled.
        unsafe {
            let n = libc::getgroups(0, std::ptr::null_mut());
            if n > 0 {
                let mut g = vec![0 as libc::gid_t; n as usize];
                let got = libc::getgroups(n, g.as_mut_ptr());
                if got > 0 {
                    g.truncate(got as usize);
                    out.extend(g);
                }
            }
        }
        out
    }

    /// The trusted group's id, when it exists and this process is in it; looked up once
    /// (a program's groups don't change while it runs).
    pub(super) fn trusted_gid() -> Option<u32> {
        static G: OnceLock<Option<u32>> = OnceLock::new();
        *G.get_or_init(|| {
            let name = super::group_name(crate::switches::value("IDN_SHM_GROUP").as_deref())?;
            let gid = crate::fsutil::group_id(&name)?;
            own_groups().contains(&gid).then_some(gid)
        })
    }

    /// `SO_PEERGROUPS` (Linux 4.13): the peer's supplementary groups as they were when it
    /// connected or listened. (The value of `asm-generic/socket.h`; SPARC's differs.)
    #[cfg(not(target_arch = "sparc64"))]
    pub(super) const SO_PEERGROUPS: libc::c_int = 59;
    #[cfg(target_arch = "sparc64")]
    pub(super) const SO_PEERGROUPS: libc::c_int = 0x003d;

    /// The supplementary groups of the program at the other end of socket `fd`: the
    /// kernel's record of the process itself, not the account databases' (which a program
    /// that dropped its groups would no longer match). Empty when the kernel won't say.
    pub(super) fn peer_groups(fd: RawFd) -> Vec<u32> {
        let mut g = vec![0 as libc::gid_t; 64];
        for _ in 0..2 {
            let mut n = (g.len() * std::mem::size_of::<libc::gid_t>()) as libc::socklen_t;
            // SAFETY: a buffer of `n` bytes, as SO_PEERGROUPS fills; on ERANGE `n` is set to
            // the room it needs.
            let r = unsafe {
                libc::getsockopt(
                    fd,
                    libc::SOL_SOCKET,
                    SO_PEERGROUPS,
                    g.as_mut_ptr() as *mut libc::c_void,
                    &mut n,
                )
            };
            let count = n as usize / std::mem::size_of::<libc::gid_t>();
            if r == 0 {
                g.truncate(count.min(g.len()));
                return g;
            }
            if io::Error::last_os_error().raw_os_error() != Some(libc::ERANGE) || count <= g.len() {
                break;
            }
            g.resize(count, 0);
        }
        Vec::new()
    }

    /// Whether a peer of account `uid` and group `gid` is trusted by a program of account
    /// `own_uid`: the same account, or (`trusted`: the group this program is in) another
    /// account in that group as its group or one of its supplementary ones (`groups`,
    /// asked only then).
    pub(super) fn trust_of(
        uid: u32,
        gid: u32,
        groups: impl FnOnce() -> Vec<u32>,
        own_uid: u32,
        trusted: Option<u32>,
    ) -> Option<Trust> {
        if uid == own_uid {
            return Some(Trust::Same);
        }
        let t = trusted?;
        (gid == t || groups().contains(&t)).then_some(Trust::Group)
    }

    /// Why the program at the other end of socket `fd` is trusted; `None`: it isn't.
    pub(super) fn peer_trust(fd: RawFd) -> Option<Trust> {
        // SAFETY: ucred is plain integers; all zeros is a valid value.
        let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
        let mut n = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: a ucred's room, as SO_PEERCRED fills.
        let r = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                &mut cred as *mut _ as *mut libc::c_void,
                &mut n,
            )
        };
        if r != 0 {
            return None;
        }
        // SAFETY: no arguments.
        let own = unsafe { libc::getuid() };
        trust_of(cred.uid, cred.gid, || peer_groups(fd), own, trusted_gid())
    }

    /// Whether an item is handed to a peer trusted as `trust`: this account always; the
    /// group's other accounts only items made to be shared.
    pub(super) fn may_have(trust: Trust, shared: bool) -> bool {
        trust == Trust::Same || shared
    }

    fn address(id: &str) -> io::Result<SocketAddr> {
        SocketAddr::from_abstract_name(format!("idn-shm-{id}").as_bytes())
    }

    /// This process's server, started on first use; when it couldn't be, tried again at
    /// most once a second (a caller may ask for each picture). (The first failure, out of
    /// descriptors for a moment, stayed for the life of the process.)
    pub(super) fn server() -> io::Result<&'static Server> {
        static S: OnceLock<&'static Server> = OnceLock::new();
        static FAILED: Mutex<Option<(Instant, String)>> = Mutex::new(None);
        if let Some(s) = S.get() {
            return Ok(s);
        }
        let mut failed = FAILED.lock_ok();
        // (Started by another thread while this one waited.)
        if let Some(s) = S.get() {
            return Ok(s);
        }
        if let Some((at, why)) = &*failed
            && at.elapsed() < Duration::from_secs(1)
        {
            return Err(io::Error::other(why.clone()));
        }
        match start_server() {
            Ok(s) => {
                *failed = None;
                Ok(S.get_or_init(|| s))
            }
            Err(e) => {
                *failed = Some((Instant::now(), e.to_string()));
                Err(e)
            }
        }
    }

    /// The server's socket and thread.
    fn start_server() -> io::Result<&'static Server> {
        let id = super::fresh_name("s").trim_start_matches("s-").to_owned();
        let l = UnixListener::bind_addr(&address(&id)?)?;
        // (The thread first: kept for the life of the process only once it runs.)
        let (tx, rx) = std::sync::mpsc::channel::<&'static Server>();
        std::thread::Builder::new()
            .name("idn-shm-share".into())
            .spawn(move || {
                let Ok(server) = rx.recv() else {
                    return;
                };
                for c in l.incoming() {
                    match c {
                        Ok(c) => {
                            let _ = serve(server, c);
                        }
                        // (Out of descriptors: no busy spin.)
                        Err(_) => std::thread::sleep(Duration::from_millis(100)),
                    }
                }
            })?;
        let server: &'static Server = Box::leak(Box::new(Server {
            id,
            items: Mutex::new(HashMap::new()),
        }));
        let _ = tx.send(server);
        Ok(server)
    }

    impl Server {
        /// Hands out `fd` as `item`: to this account, and to the trusted group's other
        /// accounts as well when `shared`.
        pub(super) fn add(&self, item: &str, fd: RawFd, shared: bool) {
            self.items.lock_ok().insert(item.to_owned(), (fd, shared));
        }

        /// Item `item` no longer handed out: its descriptor, for the caller to close.
        pub(super) fn take(&self, item: &str) -> Option<RawFd> {
            self.items.lock_ok().remove(item).map(|(fd, _)| fd)
        }
    }

    /// One request: the asker's account checked, then the region's descriptor.
    fn serve(s: &Server, mut c: UnixStream) -> io::Result<()> {
        // (Short: one at a time, and a program of this account saying nothing held the
        // others up 2 s each. A request is 80 bytes, local.)
        c.set_read_timeout(Some(Duration::from_millis(200)))?;
        // Programs of this account (as the 0600 of a named region), or of another account
        // when both are in the trusted group.
        let Some(trust) = peer_trust(c.as_raw_fd()) else {
            return Ok(());
        };
        let mut item = [0u8; 80];
        let mut got = 0;
        while got < item.len() {
            let k = c.read(&mut item[got..])?;
            if k == 0 {
                break;
            }
            got += k;
            if item[..got].contains(&b'\n') {
                break;
            }
        }
        let item = std::str::from_utf8(&item[..got]).unwrap_or("").trim();
        // Held while it goes: a region dropped meanwhile would close the descriptor, and
        // its number, reused by whatever this process opened next, would be sent instead.
        let items = s.items.lock_ok();
        match items.get(item).copied() {
            // The same descriptor for both: the group's accounts read and write as this
            // one does (and its GPU can import the memory).
            Some((fd, shared)) if may_have(trust, shared) => send_fd(&c, fd),
            // Missing, or this account's only (the plugin host's blocks).
            _ => {
                drop(items);
                send_all(&c, b"no")
            }
        }
    }

    /// `fd` across `c` (SCM_RIGHTS), with one byte.
    fn send_fd(c: &UnixStream, fd: RawFd) -> io::Result<()> {
        let mut byte = *b"y";
        let mut iov = libc::iovec {
            iov_base: byte.as_mut_ptr() as *mut libc::c_void,
            iov_len: 1,
        };
        // SAFETY: a control buffer sized for one descriptor, filled as cmsg(3) says.
        unsafe {
            let space = libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as u32) as usize;
            let mut cbuf = vec![0u8; space];
            let mut msg: libc::msghdr = std::mem::zeroed();
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = cbuf.as_mut_ptr() as *mut libc::c_void;
            msg.msg_controllen = space as _;
            let cm = libc::CMSG_FIRSTHDR(&msg);
            (*cm).cmsg_level = libc::SOL_SOCKET;
            (*cm).cmsg_type = libc::SCM_RIGHTS;
            (*cm).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<RawFd>() as u32) as _;
            std::ptr::copy_nonoverlapping(
                &fd as *const RawFd as *const u8,
                libc::CMSG_DATA(cm),
                std::mem::size_of::<RawFd>(),
            );
            // (MSG_NOSIGNAL: an asker that has gone meanwhile is an error here, not a
            // SIGPIPE, which ends a host program that doesn't ignore it.)
            loop {
                if libc::sendmsg(c.as_raw_fd(), &msg, libc::MSG_NOSIGNAL) >= 0 {
                    return Ok(());
                }
                let e = io::Error::last_os_error();
                if e.kind() != io::ErrorKind::Interrupted {
                    return Err(e);
                }
            }
        }
    }

    /// All of `bytes` to `c`, without a SIGPIPE where the other end has gone: that is an
    /// error here, and would end a host program that doesn't ignore the signal.
    fn send_all(c: &UnixStream, bytes: &[u8]) -> io::Result<()> {
        let mut sent = 0;
        while sent < bytes.len() {
            // SAFETY: `bytes[sent..]` is that long.
            let n = unsafe {
                libc::send(
                    c.as_raw_fd(),
                    bytes[sent..].as_ptr() as *const libc::c_void,
                    bytes.len() - sent,
                    libc::MSG_NOSIGNAL,
                )
            };
            if n > 0 {
                sent += n as usize;
                continue;
            }
            let e = io::Error::last_os_error();
            if n == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
        Ok(())
    }

    /// How long an asker waits for the server's answer.
    const FETCH_WAIT: Duration = Duration::from_secs(2);

    /// Region `item` from server `id`: its descriptor.
    pub(super) fn fetch(id: &str, item: &str) -> io::Result<OwnedFd> {
        let c = UnixStream::connect_addr(&address(id)?)?;
        // A server of this account, or of the trusted group's: any other user's program
        // could serve the name once its maker ended, and hand over memory it then shrinks.
        if peer_trust(c.as_raw_fd()).is_none() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the region's server isn't this account's or the trusted group's",
            ));
        }
        c.set_read_timeout(Some(FETCH_WAIT))?;
        send_all(&c, format!("{item}\n").as_bytes())?;
        let mut byte = [0u8; 1];
        let mut iov = libc::iovec {
            iov_base: byte.as_mut_ptr() as *mut libc::c_void,
            iov_len: 1,
        };
        // SAFETY: as in `send_fd`; a descriptor received is ours to own.
        unsafe {
            let space = libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as u32) as usize;
            let mut cbuf = vec![0u8; space];
            let mut msg: libc::msghdr = std::mem::zeroed();
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = cbuf.as_mut_ptr() as *mut libc::c_void;
            msg.msg_controllen = space as _;
            // (A signal in the host program ends the call early, also with a handler
            // that asks for a restart, since a timeout is set: tried again within it.)
            let until = Instant::now() + FETCH_WAIT;
            loop {
                if libc::recvmsg(c.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC) >= 0 {
                    break;
                }
                let e = io::Error::last_os_error();
                if e.kind() != io::ErrorKind::Interrupted || Instant::now() >= until {
                    return Err(e);
                }
            }
            let cm = libc::CMSG_FIRSTHDR(&msg);
            if cm.is_null()
                || (*cm).cmsg_level != libc::SOL_SOCKET
                || (*cm).cmsg_type != libc::SCM_RIGHTS
            {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "no such region (or not to be had from this account)",
                ));
            }
            let mut fd: RawFd = -1;
            std::ptr::copy_nonoverlapping(
                libc::CMSG_DATA(cm),
                &mut fd as *mut RawFd as *mut u8,
                std::mem::size_of::<RawFd>(),
            );
            Ok(OwnedFd::from_raw_fd(fd))
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::sync::atomic::{AtomicU32, Ordering};

        static PIPES: AtomicU32 = AtomicU32::new(0);

        extern "C" fn count(_: libc::c_int) {
            PIPES.fetch_add(1, Ordering::Relaxed);
        }

        /// An asker that has gone before its answer is an error to the one that answers,
        /// not a SIGPIPE: in a host program that doesn't ignore the signal it was the end.
        #[test]
        fn an_asker_that_has_gone_raises_no_signal() {
            // (Counted, not left at its default, which would end the test program.)
            // SAFETY: a handler that only adds to a counter; put back below.
            let before =
                unsafe { libc::signal(libc::SIGPIPE, count as *const () as libc::sighandler_t) };
            let (here, there) = UnixStream::pair().unwrap();
            drop(there);
            let e = send_fd(&here, here.as_raw_fd()).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::BrokenPipe, "{e}");
            let e = send_all(&here, b"no").unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::BrokenPipe, "{e}");
            // SAFETY: as it was.
            unsafe { libc::signal(libc::SIGPIPE, before) };
            assert_eq!(PIPES.load(Ordering::Relaxed), 0);
        }
    }
}

/// Windows: this process's session, the trusted group, and the security shared regions
/// are made and opened with.
#[cfg(windows)]
mod win {
    use crate::sync::LockOk as _;
    use std::io;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LocalFree};
    use windows_sys::Win32::NetworkManagement::NetManagement::{
        LOCALGROUP_MEMBERS_INFO_0, MAX_PREFERRED_LENGTH, NetApiBufferFree, NetLocalGroupGetMembers,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        GetSecurityInfo, SDDL_REVISION_1, SE_KERNEL_OBJECT,
    };
    use windows_sys::Win32::Security::{
        CheckTokenMembership, GetTokenInformation, LookupAccountNameW, OWNER_SECURITY_INFORMATION,
        PSECURITY_DESCRIPTOR, PSID, SID_NAME_USE, SidTypeAlias, TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    use windows_sys::Win32::System::SystemInformation::{ComputerNameNetBIOS, GetComputerNameExW};
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetCurrentProcessId, OpenProcessToken,
    };

    /// This process's session, asked once.
    pub(super) fn own_session() -> u32 {
        static S: OnceLock<u32> = OnceLock::new();
        *S.get_or_init(|| {
            let mut id = 0u32;
            // SAFETY: no pointers but our own out-value.
            unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut id) };
            id
        })
    }

    /// Whether this program may still try the global namespace: until making a name there
    /// fails (no `SeCreateGlobalPrivilege`: not a service; or anything else), after which
    /// every shared region goes in its session, so an output's regions are all in one
    /// namespace.
    static GLOBAL_OK: AtomicBool = AtomicBool::new(true);

    pub(super) fn may_try_global() -> bool {
        GLOBAL_OK.load(Ordering::Relaxed)
    }

    pub(super) fn global_refused() {
        GLOBAL_OK.store(false, Ordering::Relaxed);
    }

    /// A SID as its text, freed as the system allocated it.
    ///
    /// # Safety
    /// `sid` must point to a valid SID.
    unsafe fn sid_text(sid: PSID) -> Option<String> {
        let mut text: *mut u16 = std::ptr::null_mut();
        // SAFETY: a valid SID (the caller's word); `text` is allocated by the call.
        if unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 || text.is_null() {
            return None;
        }
        let mut n = 0;
        // SAFETY: a NUL-terminated string the call made, read up to its NUL, then freed.
        let s = unsafe {
            while *text.add(n) != 0 {
                n += 1;
            }
            let s = String::from_utf16_lossy(std::slice::from_raw_parts(text, n));
            LocalFree(text as _);
            s
        };
        super::is_sid_text(&s).then_some(s)
    }

    /// This process's account's SID, as text; asked once.
    fn own_sid() -> Option<&'static str> {
        static S: OnceLock<Option<String>> = OnceLock::new();
        S.get_or_init(|| {
            let mut token: HANDLE = std::ptr::null_mut();
            // SAFETY: our own process; the token handle is closed below.
            if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
                return None;
            }
            let mut buf = vec![0u64; 64];
            let mut n = 0u32;
            // SAFETY: a buffer of the size given; TOKEN_USER (and the SID it points to) is
            // written within it.
            let ok = unsafe {
                GetTokenInformation(
                    token,
                    TokenUser,
                    buf.as_mut_ptr() as *mut core::ffi::c_void,
                    (buf.len() * 8) as u32,
                    &mut n,
                )
            } != 0;
            // SAFETY: the handle opened above, closed once.
            unsafe { CloseHandle(token) };
            if !ok {
                return None;
            }
            // SAFETY: filled by the call as a TOKEN_USER, its SID inside the buffer.
            unsafe { sid_text((*(buf.as_ptr() as *const TOKEN_USER)).User.Sid) }
        })
        .as_deref()
    }

    /// The trusted group as found on this machine: its name and its SID (as the system
    /// takes it, and as text).
    #[derive(Clone)]
    pub(super) struct Group {
        name: String,
        sid: Vec<u64>,
        text: String,
    }

    /// This computer's (NetBIOS) name, which its local accounts are named under.
    fn computer_name() -> Option<String> {
        let mut buf = vec![0u16; 64];
        let mut n = buf.len() as u32;
        // SAFETY: a buffer of `n` characters; on success `n` is the length written (no NUL).
        if unsafe { GetComputerNameExW(ComputerNameNetBIOS, buf.as_mut_ptr(), &mut n) } == 0 {
            return None;
        }
        buf.truncate(n as usize);
        Some(String::from_utf16_lossy(&buf)).filter(|s| !s.is_empty())
    }

    /// Local group `name` of this computer (`COMPUTER\NAME`, and a local group: no
    /// domain's account, no user of that name).
    fn lookup_group(name: &str) -> Option<Group> {
        let wide = crate::win::wide(&format!("{}\\{name}", computer_name()?));
        let (mut sid_len, mut dom_len) = (0u32, 0u32);
        let mut kind: SID_NAME_USE = 0;
        // SAFETY: a size query (no buffers), then buffers of the sizes it said.
        unsafe {
            LookupAccountNameW(
                std::ptr::null(),
                wide.as_ptr(),
                std::ptr::null_mut(),
                &mut sid_len,
                std::ptr::null_mut(),
                &mut dom_len,
                &mut kind,
            );
            if sid_len == 0 {
                return None;
            }
            let mut sid = vec![0u64; (sid_len as usize).div_ceil(8)];
            let mut dom = vec![0u16; dom_len.max(1) as usize];
            if LookupAccountNameW(
                std::ptr::null(),
                wide.as_ptr(),
                sid.as_mut_ptr() as PSID,
                &mut sid_len,
                dom.as_mut_ptr(),
                &mut dom_len,
                &mut kind,
            ) == 0
                || kind != SidTypeAlias
            {
                return None;
            }
            let text = sid_text(sid.as_mut_ptr() as PSID)?;
            Some(Group {
                name: name.to_owned(),
                sid,
                text,
            })
        }
    }

    /// How soon a group not found is looked for again: made after this program started
    /// (the installer's `idn-node group-setup`), it is found without a restart.
    const GROUP_RETRY: Duration = Duration::from_secs(5);

    /// The trusted group, when there is one (`IDN_SHM_GROUP`, a local group of this
    /// computer). Found, it is kept for the run; not found, asked again after
    /// [`GROUP_RETRY`].
    fn group() -> Option<Group> {
        static G: Mutex<Option<(Option<Group>, Instant)>> = Mutex::new(None);
        let name = super::group_name(crate::switches::value("IDN_SHM_GROUP").as_deref())?;
        let mut g = G.lock_ok();
        if let Some((found, at)) = &*g
            && (found.is_some() || at.elapsed() < GROUP_RETRY)
        {
            return found.clone();
        }
        let found = lookup_group(&name);
        *g = Some((found.clone(), Instant::now()));
        found
    }

    /// The trusted group when this program is in it (its token says so) or is SYSTEM (the
    /// service, which all trust): as on Linux, a program outside the group neither shares
    /// with it nor trusts its members.
    pub(super) fn trusted_group() -> Option<Group> {
        let g = group()?;
        if own_sid() == Some(super::SYSTEM_SID) {
            return Some(g);
        }
        let mut member = 0;
        // SAFETY: no token (this thread's or process's own); a SID the lookup filled.
        let ok = unsafe {
            CheckTokenMembership(std::ptr::null_mut(), g.sid.as_ptr() as PSID, &mut member)
        } != 0;
        (ok && member != 0).then_some(g)
    }

    /// The SIDs (as text) of the group's direct members.
    fn group_members(g: &Group) -> Vec<String> {
        let name = crate::win::wide(&g.name);
        let mut buf: *mut u8 = std::ptr::null_mut();
        let (mut read, mut total, mut resume) = (0u32, 0u32, 0usize);
        // SAFETY: level 0 (an array of LOCALGROUP_MEMBERS_INFO_0), all of it in one buffer
        // the call allocates, freed below.
        let r = unsafe {
            NetLocalGroupGetMembers(
                std::ptr::null(),
                name.as_ptr(),
                0,
                &mut buf,
                MAX_PREFERRED_LENGTH,
                &mut read,
                &mut total,
                &mut resume,
            )
        };
        let mut out = Vec::new();
        if r == 0 && !buf.is_null() {
            // SAFETY: `read` entries, each with a SID pointer into the same buffer.
            unsafe {
                let entries = std::slice::from_raw_parts(
                    buf as *const LOCALGROUP_MEMBERS_INFO_0,
                    read as usize,
                );
                out.extend(entries.iter().filter_map(|e| sid_text(e.lgrmi0_sid)));
            }
        }
        if !buf.is_null() {
            // SAFETY: the buffer the call allocated, freed once.
            unsafe { NetApiBufferFree(buf as *const core::ffi::c_void) };
        }
        out
    }

    /// Whether mapping `handle` (opened with `READ_CONTROL`) was made by a program trusted
    /// here ([`super::owner_trusted`]): its owner as the object itself records it.
    pub(super) fn check_owner(handle: HANDLE) -> io::Result<()> {
        let mut owner: PSID = std::ptr::null_mut();
        let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: a live handle (the caller's); `owner` points into `sd`, which the call
        // allocates and is freed below, after the owner is read.
        let r = unsafe {
            GetSecurityInfo(
                handle,
                SE_KERNEL_OBJECT,
                OWNER_SECURITY_INFORMATION,
                &mut owner,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut sd,
            )
        };
        if r != 0 {
            return Err(io::Error::from_raw_os_error(r as i32));
        }
        // SAFETY: the owner SID inside `sd`, read before `sd` is freed (once).
        let text = unsafe {
            let t = if owner.is_null() {
                None
            } else {
                sid_text(owner)
            };
            LocalFree(sd as _);
            t
        };
        let g = trusted_group();
        let trusted = text.is_some_and(|t| {
            super::owner_trusted(&t, own_sid(), g.as_ref().map(|g| g.text.as_str()), || {
                g.as_ref().map(group_members).unwrap_or_default()
            })
        });
        if trusted {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the region's maker isn't this account, SYSTEM or the trusted group's",
            ))
        }
    }

    /// The access list of shared regions in SDDL: none when this program has no trusted
    /// group (off, no such local group, or not in it): shared regions are then this
    /// account's, as others.
    fn sddl() -> Option<String> {
        let g = trusted_group()?;
        Some(super::shared_sddl(own_sid()?, &g.text))
    }

    /// A security descriptor for a shared region, freed when dropped.
    pub(super) struct Descriptor(pub(super) PSECURITY_DESCRIPTOR);

    impl Descriptor {
        /// The shared regions' descriptor; `None` without a trusted group.
        pub(super) fn shared() -> Option<Descriptor> {
            let text = crate::win::wide(&sddl()?);
            let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
            // SAFETY: a NUL-terminated SDDL string; on success `sd` is allocated by the
            // system and freed in `drop`.
            let ok = unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    text.as_ptr(),
                    SDDL_REVISION_1,
                    &mut sd,
                    std::ptr::null_mut(),
                )
            } != 0;
            ok.then_some(Descriptor(sd))
        }
    }

    impl Drop for Descriptor {
        fn drop(&mut self) {
            // SAFETY: allocated by the conversion in `shared`, freed once.
            unsafe { LocalFree(self.0 as _) };
        }
    }
}

// SAFETY: the mapping is plain memory; who writes where is the users' protocol (each
// user here keeps writers and readers apart, with sequence stamps).
unsafe impl Send for Region {}
unsafe impl Sync for Region {}

/// A name no other region has and no other program can guess: the prefix and 16 hex
/// digits from the OS's randomness (the standard library's per-process hash seeds).
fn fresh_name(prefix: &str) -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(crate::epoch::now().as_nanos());
    h.write_u32(std::process::id());
    format!("{prefix}-{:016x}", h.finish())
}

/// A name as this module makes them: short, letters, digits and dashes.
fn check_name(name: &str) -> io::Result<()> {
    if name.is_empty()
        || name.len() > 64
        || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a region's name",
        ));
    }
    Ok(())
}

/// A descriptor this process hands out by name, through the same share server as its
/// regions (Linux): GPU memory exported as a descriptor (idn-extensions.md §E.27), to
/// programs of this account and of the trusted group's other accounts, as a shared
/// region. Its name is `PREFIX-SERVER-ITEM`. Dropped, it is handed out no more and closed;
/// what others took stays theirs.
#[cfg(target_os = "linux")]
pub struct SharedFd {
    name: String,
    item: String,
}

#[cfg(target_os = "linux")]
impl SharedFd {
    pub fn new(prefix: &str, fd: std::os::fd::OwnedFd) -> io::Result<SharedFd> {
        use std::os::fd::IntoRawFd;
        let server = share::server()?;
        let item = fresh_name("r").trim_start_matches("r-").to_owned();
        // Shared as the rings are: a picture on the GPU goes where its ring's slot goes.
        server.add(&item, fd.into_raw_fd(), true);
        Ok(SharedFd {
            name: format!("{prefix}-{}-{item}", server.id),
            item,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }
}

#[cfg(target_os = "linux")]
impl Drop for SharedFd {
    fn drop(&mut self) {
        if let Ok(s) = share::server()
            && let Some(fd) = s.take(&self.item)
        {
            // SAFETY: the descriptor given to `new`, ours alone since.
            unsafe { libc::close(fd) };
        }
    }
}

/// The descriptor another program shares as `name` ([`SharedFd`]).
#[cfg(target_os = "linux")]
pub fn fetch_fd(name: &str) -> io::Result<std::os::fd::OwnedFd> {
    check_name(name)?;
    let mut parts = name.rsplitn(3, '-');
    let (item, server) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    share::fetch(server, item)
}

impl Region {
    /// A new region of `len` bytes (zeroed), named after `prefix`, for programs of this
    /// account.
    pub fn create(prefix: &str, len: usize) -> io::Result<Region> {
        Self::make(prefix, len, false)
    }

    /// As [`create`](Self::create), and for programs of other accounts in the trusted
    /// group too, to read and write (`IDN_SHM_GROUP`, default `idn`, off: this account
    /// only): a `machine/2` ring (§E.26). Linux: handed to them by the share server.
    /// Windows: made with an access list for SYSTEM, this account and the group when this
    /// program is in the group or is SYSTEM (else this account's, as `create`), in the
    /// global namespace when this program may (a service) or else in its session's
    /// ([`namespace`](Self::namespace), for the offer). macOS: as `create`.
    pub fn create_shared(prefix: &str, len: usize) -> io::Result<Region> {
        Self::make(prefix, len, true)
    }

    fn make(prefix: &str, len: usize, shared: bool) -> io::Result<Region> {
        #[cfg(all(unix, not(target_os = "linux")))]
        let _ = shared;
        #[cfg(target_os = "linux")]
        {
            // `PREFIX-SERVER-ITEM`: this process's share server, then the region.
            let server = share::server()?;
            let item = fresh_name("r").trim_start_matches("r-").to_owned();
            let name = format!("{prefix}-{}-{item}", server.id);
            // SAFETY: memfd_create, ftruncate and mmap as documented.
            unsafe {
                let fd = libc::memfd_create(
                    c"idn-shm".as_ptr(),
                    libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
                );
                if fd < 0 {
                    return Err(io::Error::last_os_error());
                }
                // Sealed at its size: no program it is given to can shrink it under the
                // others (they'd fault reading it).
                if libc::ftruncate(fd, len as libc::off_t) != 0
                    || libc::fcntl(
                        fd,
                        libc::F_ADD_SEALS,
                        libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL,
                    ) != 0
                {
                    let e = io::Error::last_os_error();
                    libc::close(fd);
                    return Err(e);
                }
                let r = Self::map_fd(&name, fd, len, true);
                match &r {
                    Ok(_) => server.add(&item, fd, shared),
                    Err(_) => {
                        libc::close(fd);
                    }
                }
                r
            }
        }
        #[cfg(all(unix, not(target_os = "linux")))]
        {
            let name = fresh_name(prefix);
            // SAFETY: OS calls as documented; the name is ours alone.
            unsafe { Self::map(&name, len, true) }
        }
        #[cfg(windows)]
        {
            let name = fresh_name(prefix);
            Self::create_win(&name, len, shared)
        }
    }

    /// The region `name` another program of this account made, `len` bytes of it.
    pub fn open(name: &str, len: usize) -> io::Result<Region> {
        Self::open_shared(name, len, None)
    }

    /// The region `name` another program made with [`create_shared`](Self::create_shared),
    /// of this account or the trusted group's, `len` bytes of it, to read and write.
    /// Windows: looked for in namespace `ns` as its offer says ([`open_names`]); unsaid,
    /// this session's.
    pub fn open_shared(name: &str, len: usize, ns: Option<Namespace>) -> io::Result<Region> {
        check_name(name)?;
        #[cfg(target_os = "linux")]
        {
            let _ = ns;
            // From the maker's share server (`PREFIX-SERVER-ITEM`).
            let mut parts = name.rsplitn(3, '-');
            let (item, server) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
            let fd = share::fetch(server, item)?;
            // SAFETY: a descriptor of a memfd, mapped after its size is checked; closed when
            // `fd` drops (the mapping keeps the memory).
            unsafe {
                use std::os::fd::AsRawFd;
                Self::map_fd(name, fd.as_raw_fd(), len, false)
            }
        }
        #[cfg(all(unix, not(target_os = "linux")))]
        {
            let _ = ns;
            // SAFETY: OS calls as documented; the name is checked above.
            unsafe { Self::map(name, len, false) }
        }
        #[cfg(windows)]
        {
            let own = win::own_session();
            let mut last = io::Error::from(io::ErrorKind::NotFound);
            for full in open_names(name, ns, own) {
                // Anywhere but this session's own namespace, its maker is checked.
                let check = !full.starts_with("Local\\");
                // SAFETY: a name checked above, in a namespace prefix of our own.
                match unsafe { Self::open_win(name, &full, len, check) } {
                    Ok(mut r) => {
                        r.ns = ns.unwrap_or(Namespace::Session(own));
                        return Ok(r);
                    }
                    Err(e) => last = e,
                }
            }
            Err(last)
        }
    }

    /// Maps `len` bytes of descriptor `fd` (its size checked when not made here).
    #[cfg(target_os = "linux")]
    unsafe fn map_fd(name: &str, fd: i32, len: usize, create: bool) -> io::Result<Region> {
        if !create {
            // SAFETY: `fd` is the caller's open descriptor; a zeroed stat (plain data) for fstat to
            // fill.
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            if unsafe { libc::fstat(fd, &mut st) } != 0 || (st.st_size as usize) < len {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "the region is shorter",
                ));
            }
            // Sealed against shrinking, or it could be cut under this mapping.
            // SAFETY: a query on the caller's open descriptor.
            let seals = unsafe { libc::fcntl(fd, libc::F_GET_SEALS) };
            if seals < 0 || seals & libc::F_SEAL_SHRINK == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "the region isn't sealed",
                ));
            }
        }
        // SAFETY: a new shared mapping of `len` bytes of a file at least that long (sized by the
        // caller when made here, else checked above and sealed against shrinking); unmapped in
        // `Drop`.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Region {
            name: name.to_owned(),
            ptr: ptr as *mut u8,
            len,
            owner: create,
        })
    }

    #[cfg(all(unix, not(target_os = "linux")))]
    unsafe fn map(name: &str, len: usize, create: bool) -> io::Result<Region> {
        let path = std::ffi::CString::new(format!("/{name}")).map_err(io::Error::other)?;
        let flags = if create {
            libc::O_CREAT | libc::O_EXCL | libc::O_RDWR
        } else {
            libc::O_RDWR
        };
        // SAFETY: a NUL-terminated name of our own.
        let fd = unsafe { shm_open(path.as_ptr(), flags, 0o600) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let fail = |e: io::Error| {
            // SAFETY: `fd` is ours and still open (closed only after the last `fail`); the name is
            // unlinked only when this call made it.
            unsafe {
                libc::close(fd);
                if create {
                    shm_unlink(path.as_ptr());
                }
            }
            Err(e)
        };
        // SAFETY: `fd` is ours, opened read-write.
        if create && unsafe { libc::ftruncate(fd, len as libc::off_t) } != 0 {
            return fail(io::Error::last_os_error());
        }
        if !create {
            // Never mapped past its end (a short region would fault on access).
            // SAFETY: `fd` is ours; a zeroed stat (plain data) for fstat to fill.
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            if unsafe { libc::fstat(fd, &mut st) } != 0 || (st.st_size as usize) < len {
                return fail(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "the region is shorter",
                ));
            }
        }
        // SAFETY: a new shared mapping of `len` bytes of an object at least that long (made so or
        // checked above); unmapped in `Drop`.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return fail(io::Error::last_os_error());
        }
        // SAFETY: ours, closed once; the mapping keeps the memory.
        unsafe { libc::close(fd) };
        Ok(Region {
            name: name.to_owned(),
            ptr: ptr as *mut u8,
            len,
            owner: create,
        })
    }

    /// Windows: a new mapping named `name`: shared (with the group's access list, in the
    /// global namespace when this program may), or this account's in `Local\`.
    #[cfg(windows)]
    fn create_win(name: &str, len: usize, shared: bool) -> io::Result<Region> {
        use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
        let sd = if shared {
            win::Descriptor::shared()
        } else {
            None
        };
        let sa = sd.as_ref().map(|d| SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: d.0,
            bInheritHandle: 0,
        });
        let sa_ptr = sa
            .as_ref()
            .map_or(std::ptr::null(), |s| s as *const SECURITY_ATTRIBUTES);
        if sd.is_some() && win::may_try_global() {
            // SAFETY: a name of our own; the attributes outlive the call.
            match unsafe { Self::create_mapping(name, "Global", len, sa_ptr, Namespace::Global) } {
                Ok(r) => return Ok(r),
                // No right to make global names (not a service), or any other failure
                // there: its session's, from now on.
                Err(_) => win::global_refused(),
            }
        }
        let ns = Namespace::Session(win::own_session());
        // SAFETY: as above.
        unsafe { Self::create_mapping(name, "Local", len, sa_ptr, ns) }
    }

    /// Windows: mapping `PREFIX\name` made, `len` bytes, with security `sa` (null: the
    /// default, this account's), and mapped.
    #[cfg(windows)]
    unsafe fn create_mapping(
        name: &str,
        prefix: &str,
        len: usize,
        sa: *const windows_sys::Win32::Security::SECURITY_ATTRIBUTES,
        ns: Namespace,
    ) -> io::Result<Region> {
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Memory::{CreateFileMappingW, PAGE_READWRITE};
        let wide = crate::win::wide(&format!("{prefix}\\{name}"));
        // SAFETY: a paging-file mapping with a NUL-terminated name of our own; `sa` is null
        // or the caller's live attributes.
        let h = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                sa,
                PAGE_READWRITE,
                (len as u64 >> 32) as u32,
                len as u32,
                wide.as_ptr(),
            )
        };
        if h.is_null() {
            return Err(io::Error::last_os_error());
        }
        // A name that existed already isn't ours.
        // SAFETY: no arguments; read right after the call it reports on.
        if unsafe { windows_sys::Win32::Foundation::GetLastError() }
            == windows_sys::Win32::Foundation::ERROR_ALREADY_EXISTS
        {
            // SAFETY: the handle just made, not kept.
            unsafe { CloseHandle(h) };
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "the region's name",
            ));
        }
        // SAFETY: a live mapping of `len` bytes, ours.
        unsafe { Self::view(name, h, len, true, ns) }
    }

    /// Windows: the mapping `full` (a namespace prefix and `name`) opened to read and
    /// write; with `check`, only when its owner is trusted ([`owner_trusted`]): a name in
    /// the global namespace or another session's could be any account's.
    #[cfg(windows)]
    unsafe fn open_win(name: &str, full: &str, len: usize, check: bool) -> io::Result<Region> {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Memory::{FILE_MAP_ALL_ACCESS, OpenFileMappingW};
        let wide = crate::win::wide(full);
        // SAFETY: a NUL-terminated name. (All access includes READ_CONTROL, for the owner.)
        let h = unsafe { OpenFileMappingW(FILE_MAP_ALL_ACCESS, 0, wide.as_ptr()) };
        if h.is_null() {
            return Err(io::Error::last_os_error());
        }
        if check && let Err(e) = win::check_owner(h) {
            // SAFETY: the handle just opened, not kept.
            unsafe { CloseHandle(h) };
            return Err(e);
        }
        // SAFETY: a live mapping, ours to close; a view longer than it fails.
        unsafe { Self::view(name, h, len, false, Namespace::Session(win::own_session())) }
    }

    /// Windows: `len` bytes of mapping `handle` mapped to read and write; the handle is
    /// closed if that fails, else kept by the region.
    #[cfg(windows)]
    unsafe fn view(
        name: &str,
        handle: windows_sys::Win32::Foundation::HANDLE,
        len: usize,
        create: bool,
        ns: Namespace,
    ) -> io::Result<Region> {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Memory::{FILE_MAP_ALL_ACCESS, MapViewOfFile};
        // SAFETY: `handle` is a live mapping (the caller's); a view longer than the mapping
        // fails.
        let view = unsafe { MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, len) };
        if view.Value.is_null() {
            let e = io::Error::last_os_error();
            // SAFETY: the mapping's handle, not kept.
            unsafe { CloseHandle(handle) };
            return Err(e);
        }
        Ok(Region {
            name: name.to_owned(),
            ptr: view.Value as *mut u8,
            len,
            owner: create,
            handle,
            ns,
        })
    }

    /// Its name, for the other program.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Windows: the namespace its name is in, for the offer; elsewhere none.
    pub fn namespace(&self) -> Option<Namespace> {
        #[cfg(windows)]
        {
            Some(self.ns)
        }
        #[cfg(not(windows))]
        {
            None
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The region's memory. Other programs write it too: what is read is only as good as
    /// the users' protocol keeps it.
    pub fn as_ptr(&self) -> *mut u8 {
        self.ptr
    }

    /// Copies `src` in at `at`; false (nothing copied) when it doesn't fit.
    pub fn write(&self, at: usize, src: &[u8]) -> bool {
        match at.checked_add(src.len()) {
            Some(end) if end <= self.len => {
                // SAFETY: within the mapping.
                unsafe { std::ptr::copy_nonoverlapping(src.as_ptr(), self.ptr.add(at), src.len()) };
                true
            }
            _ => false,
        }
    }

    /// Copies `dst.len()` bytes out from `at`; false when that is past the end.
    pub fn read(&self, at: usize, dst: &mut [u8]) -> bool {
        match at.checked_add(dst.len()) {
            Some(end) if end <= self.len => {
                // SAFETY: within the mapping.
                unsafe {
                    std::ptr::copy_nonoverlapping(self.ptr.add(at), dst.as_mut_ptr(), dst.len())
                };
                true
            }
            _ => false,
        }
    }

    /// The u64 at `at` (8-aligned), as an atomic: sequence stamps between programs.
    pub fn atomic_u64(&self, at: usize) -> Option<&std::sync::atomic::AtomicU64> {
        if !at.is_multiple_of(8) || at.checked_add(8).is_none_or(|e| e > self.len) {
            return None;
        }
        // SAFETY: aligned, within the mapping, and the mapping lives as long as `self`.
        Some(unsafe { &*(self.ptr.add(at) as *const std::sync::atomic::AtomicU64) })
    }
}

impl Drop for Region {
    fn drop(&mut self) {
        // Linux: no longer handed out; the descriptor closed (the memory goes with the
        // last mapping, here or in another program).
        #[cfg(target_os = "linux")]
        // SAFETY: the mapping made in `map_fd`, unmapped once, here; a descriptor taken back from
        // the share server is ours to close.
        unsafe {
            libc::munmap(self.ptr as *mut libc::c_void, self.len);
            if self.owner
                && let Ok(s) = share::server()
                && let Some(item) = self.name.rsplit('-').next()
                && let Some(fd) = s.take(item)
            {
                libc::close(fd);
            }
        }
        #[cfg(all(unix, not(target_os = "linux")))]
        // SAFETY: the mapping made in `map`, unmapped once, here; the name unlinked only by its
        // maker.
        unsafe {
            libc::munmap(self.ptr as *mut libc::c_void, self.len);
            if self.owner
                && let Ok(p) = std::ffi::CString::new(format!("/{}", self.name))
            {
                shm_unlink(p.as_ptr());
            }
        }
        #[cfg(windows)]
        // SAFETY: the view and handle from `view`, released once, here.
        unsafe {
            use windows_sys::Win32::System::Memory::{MEMORY_MAPPED_VIEW_ADDRESS, UnmapViewOfFile};
            UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                Value: self.ptr as *mut core::ffi::c_void,
            });
            windows_sys::Win32::Foundation::CloseHandle(self.handle);
            let _ = self.owner;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Namespace, Region};

    #[test]
    fn a_region_made_here_is_seen_through_its_name() {
        let a = Region::create("idn-test", 1 << 16).unwrap();
        let b = Region::open(a.name(), 1 << 16).unwrap();
        assert!(a.write(100, b"hello"));
        let mut got = [0u8; 5];
        assert!(b.read(100, &mut got));
        assert_eq!(&got, b"hello");
        a.atomic_u64(8)
            .unwrap()
            .store(42, std::sync::atomic::Ordering::Release);
        assert_eq!(
            b.atomic_u64(8)
                .unwrap()
                .load(std::sync::atomic::Ordering::Acquire),
            42
        );
        assert!(!a.write((1 << 16) - 2, b"xyz"), "past the end");
        assert!(
            Region::open(a.name(), 1 << 20).is_err() || cfg!(windows),
            "longer than it is"
        );
        assert!(Region::open("../etc", 16).is_err());
        #[cfg(unix)]
        let name = a.name().to_owned();
        drop(a);
        drop(b);
        #[cfg(unix)]
        assert!(Region::open(&name, 16).is_err(), "gone with its maker");
    }

    /// A shared region is opened by its name and the offer's namespace, to read and write
    /// both ways (here by this account, which the group rule doesn't change).
    #[test]
    fn a_shared_region_is_read_and_written_both_ways() {
        let a = Region::create_shared("idn-test", 1 << 16).unwrap();
        let b = Region::open_shared(a.name(), 1 << 16, a.namespace()).unwrap();
        assert!(a.write(64, b"from a"));
        assert!(b.write(128, b"from b"));
        let mut got = [0u8; 6];
        assert!(b.read(64, &mut got) && &got == b"from a");
        assert!(a.read(128, &mut got) && &got == b"from b");
        assert_eq!(a.namespace().is_some(), cfg!(windows));
    }

    /// A descriptor shared by name reaches another asker (here, this process) as the same
    /// file, and is handed out no more once dropped.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_shared_descriptor_is_fetched_by_its_name() {
        use std::io::{Read, Seek, Write};
        // SAFETY: a NUL-terminated name; the descriptor is checked before it is owned.
        let fd = unsafe { libc::memfd_create(c"t".as_ptr(), libc::MFD_CLOEXEC) };
        assert!(fd >= 0, "memfd_create: {}", std::io::Error::last_os_error());
        // SAFETY: a new descriptor no one else owns.
        let mut f = std::fs::File::from(unsafe {
            use std::os::fd::FromRawFd;
            std::os::fd::OwnedFd::from_raw_fd(fd)
        });
        f.write_all(b"gpu").unwrap();
        let shared = super::SharedFd::new("idn-test", f.try_clone().unwrap().into()).unwrap();
        let mut g = std::fs::File::from(super::fetch_fd(shared.name()).unwrap());
        g.rewind().unwrap();
        let mut got = String::new();
        g.read_to_string(&mut got).unwrap();
        assert_eq!(got, "gpu");
        let name = shared.name().to_owned();
        drop(shared);
        assert!(super::fetch_fd(&name).is_err());
        assert!(super::fetch_fd("../x").is_err());
    }

    /// The trusted group is `idn` unless `IDN_SHM_GROUP` names another, none when set off.
    #[test]
    fn the_trusted_group_is_idn_unless_set() {
        use super::group_name;
        assert_eq!(group_name(None).as_deref(), Some("idn"));
        assert_eq!(group_name(Some("")).as_deref(), Some("idn"));
        assert_eq!(group_name(Some(" media ")).as_deref(), Some("media"));
        for off in ["off", "0", "No", "FALSE"] {
            assert_eq!(group_name(Some(off)), None, "{off}");
        }
    }

    /// The same account always; another only in the trusted group (this program's), as
    /// its group or a supplementary one, and then only for shared items.
    #[cfg(target_os = "linux")]
    #[test]
    fn another_account_is_trusted_in_the_group_only() {
        use super::share::{Trust, may_have, trust_of};
        let unasked = || -> Vec<u32> { panic!("groups asked for the same account") };
        assert_eq!(trust_of(1000, 1000, unasked, 1000, None), Some(Trust::Same));
        assert_eq!(trust_of(1000, 5, unasked, 1000, Some(7)), Some(Trust::Same));
        assert_eq!(trust_of(1001, 7, Vec::new, 1000, None), None, "no group");
        assert_eq!(
            trust_of(1001, 7, Vec::new, 1000, Some(7)),
            Some(Trust::Group)
        );
        assert_eq!(
            trust_of(1001, 1001, || vec![3, 7], 1000, Some(7)),
            Some(Trust::Group)
        );
        assert_eq!(trust_of(1001, 1001, || vec![3, 8], 1000, Some(7)), None);
        assert!(may_have(Trust::Same, false) && may_have(Trust::Same, true));
        assert!(may_have(Trust::Group, true));
        assert!(!may_have(Trust::Group, false), "this account's only");
    }

    /// The kernel's record of a peer's groups matches this process's own, and a peer of
    /// this process is trusted as the same account.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_peer_of_this_process_has_its_groups() {
        use std::os::fd::AsRawFd;
        let (a, _b) = std::os::unix::net::UnixStream::pair().unwrap();
        let own = super::share::own_groups();
        // SAFETY: no arguments.
        assert!(own.contains(&unsafe { libc::getegid() }));
        let mut supplementary = own[2..].to_vec();
        supplementary.sort_unstable();
        supplementary.dedup();
        let mut peer = super::share::peer_groups(a.as_raw_fd());
        peer.sort_unstable();
        peer.dedup();
        // Where the kernel doesn't keep them (SO_PEERGROUPS: Linux 4.13; gVisor): nothing
        // to compare.
        let mut n: libc::socklen_t = 0;
        // SAFETY: a size query, no buffer.
        let r = unsafe {
            libc::getsockopt(
                a.as_raw_fd(),
                libc::SOL_SOCKET,
                super::share::SO_PEERGROUPS,
                std::ptr::null_mut(),
                &mut n,
            )
        };
        let unsupported =
            r != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOPROTOOPT);
        if !unsupported {
            assert_eq!(peer, supplementary);
        }
        assert_eq!(
            super::share::peer_trust(a.as_raw_fd()),
            Some(super::share::Trust::Same)
        );
    }

    /// The namespace as an offer carries it, and the names a receiver tries: its own
    /// session's `Local\`, another session's `Session\N\`, or `Global\`.
    #[test]
    fn a_region_is_opened_in_the_namespace_its_offer_names() {
        use super::open_names;
        for ns in [
            Namespace::Global,
            Namespace::Session(0),
            Namespace::Session(3),
        ] {
            assert_eq!(Namespace::parse(&ns.as_attr()), Some(ns));
        }
        assert_eq!(Namespace::Session(2).as_attr(), "session:2");
        assert_eq!(Namespace::parse("session:x"), None);
        assert_eq!(Namespace::parse("local"), None);
        assert_eq!(open_names("idn-a-1", None, 1), ["Local\\idn-a-1"]);
        assert_eq!(
            open_names("idn-a-1", Some(Namespace::Session(1)), 1),
            ["Local\\idn-a-1"]
        );
        assert_eq!(
            open_names("idn-a-1", Some(Namespace::Session(2)), 1),
            ["Session\\2\\idn-a-1"]
        );
        assert_eq!(
            open_names("idn-a-1", Some(Namespace::Global), 0),
            ["Global\\idn-a-1"]
        );
    }

    /// Windows: a mapping's owner is trusted when it is SYSTEM, the Administrators or this
    /// account; else only with a trusted group, as the group or one of its members.
    #[test]
    fn a_mapping_is_trusted_by_its_owner() {
        use super::owner_trusted;
        let own = Some("S-1-5-21-1-2-3-1001");
        let group = Some("S-1-5-21-1-2-3-1010");
        let unasked = || -> Vec<String> { panic!("members asked for a trusted owner") };
        assert!(owner_trusted("S-1-5-18", own, None, unasked));
        assert!(owner_trusted("S-1-5-32-544", own, None, unasked));
        assert!(owner_trusted("S-1-5-21-1-2-3-1001", own, None, unasked));
        assert!(
            !owner_trusted("S-1-5-21-1-2-3-1002", own, None, Vec::new),
            "no group"
        );
        assert!(owner_trusted("S-1-5-21-1-2-3-1010", own, group, unasked));
        let members = || vec!["S-1-5-21-1-2-3-1002".to_owned()];
        assert!(owner_trusted("S-1-5-21-1-2-3-1002", own, group, members));
        assert!(
            !owner_trusted("S-1-5-21-1-2-3-1003", own, group, members),
            "not a member"
        );
        assert!(!owner_trusted("S-1-5-21-1-2-3-1002", None, None, members));
    }

    /// A shared region's access list: SYSTEM, the maker and the group, nothing inherited.
    #[test]
    fn the_access_list_names_system_the_maker_and_the_group() {
        let owner = "S-1-5-21-1111-2222-3333-1001";
        let group = "S-1-5-21-1111-2222-3333-1010";
        assert_eq!(
            super::shared_sddl(owner, group),
            "D:P(A;;GA;;;SY)(A;;GA;;;S-1-5-21-1111-2222-3333-1001)(A;;GA;;;S-1-5-21-1111-2222-3333-1010)"
        );
        assert!(super::is_sid_text(owner));
        assert!(!super::is_sid_text("S-1-5)(A;;GA;;;WD"));
        assert!(!super::is_sid_text("SY"));
    }
}
