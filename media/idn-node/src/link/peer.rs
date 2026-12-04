//! Which process holds a TCP socket on this machine (Windows, from the system's TCP
//! table with owners, `GetExtendedTcpTable`): the local API's desktop worker is checked to
//! be the process the service launched (§N.48.2), and the setup commands check that the
//! port they send the API token to is the service's (§N.2.1).
//!
//! Off Windows there is nothing here: Linux reads `/proc/net/tcp` where it needs to.

#[cfg(windows)]
pub use imp::*;

#[cfg(windows)]
mod imp {
    use std::io;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetExtendedTcpTable, MIB_TCP6ROW_OWNER_PID, MIB_TCP6TABLE_OWNER_PID,
        MIB_TCPROW_OWNER_PID, MIB_TCPTABLE_OWNER_PID, TCP_TABLE_OWNER_PID_ALL,
    };

    /// `AF_INET`, `AF_INET6`.
    const AF_INET: u32 = 2;
    const AF_INET6: u32 = 23;
    /// `MIB_TCP_STATE_LISTEN`, `MIB_TCP_STATE_ESTAB`.
    const LISTEN: u32 = 2;
    const ESTABLISHED: u32 = 5;
    /// `ERROR_INSUFFICIENT_BUFFER`.
    const TOO_SMALL: u32 = 122;

    /// One socket of the table: its state, its two ends and its process.
    #[derive(Debug, Clone, Copy)]
    struct Row {
        state: u32,
        local: SocketAddr,
        remote: SocketAddr,
        pid: u32,
    }

    /// A port as the table keeps it (network order in the low 16 bits).
    fn port(p: u32) -> u16 {
        u16::from_be(p as u16)
    }

    /// The table of one address family, as raw bytes (aligned for the rows).
    fn table(family: u32) -> io::Result<Vec<u64>> {
        let mut size = 0u32;
        // A table that grows between the two calls is asked for again.
        for _ in 0..8 {
            let mut buf = vec![0u64; (size as usize).div_ceil(8).max(1)];
            // SAFETY: `buf` holds at least `size` bytes, 8-aligned; `size` is ours.
            let r = unsafe {
                GetExtendedTcpTable(
                    buf.as_mut_ptr().cast(),
                    &mut size,
                    0,
                    family,
                    TCP_TABLE_OWNER_PID_ALL,
                    0,
                )
            };
            match r {
                0 => return Ok(buf),
                TOO_SMALL => continue,
                e => return Err(io::Error::from_raw_os_error(e as i32)),
            }
        }
        Err(io::Error::other("the TCP table kept growing"))
    }

    fn rows() -> io::Result<Vec<Row>> {
        let mut out = Vec::new();
        let v4 = table(AF_INET)?;
        // SAFETY: a table GetExtendedTcpTable filled: its count, then that many rows.
        unsafe {
            let t = v4.as_ptr() as *const MIB_TCPTABLE_OWNER_PID;
            let n = (*t).dwNumEntries as usize;
            let first = (*t).table.as_ptr();
            for i in 0..n {
                let r: &MIB_TCPROW_OWNER_PID = &*first.add(i);
                out.push(Row {
                    state: r.dwState,
                    local: SocketAddr::new(
                        IpAddr::V4(Ipv4Addr::from(r.dwLocalAddr.to_ne_bytes())),
                        port(r.dwLocalPort),
                    ),
                    remote: SocketAddr::new(
                        IpAddr::V4(Ipv4Addr::from(r.dwRemoteAddr.to_ne_bytes())),
                        port(r.dwRemotePort),
                    ),
                    pid: r.dwOwningPid,
                });
            }
        }
        // (No IPv6 on the machine: the IPv4 table alone.)
        if let Ok(v6) = table(AF_INET6) {
            // SAFETY: as above, for the IPv6 table.
            unsafe {
                let t = v6.as_ptr() as *const MIB_TCP6TABLE_OWNER_PID;
                let n = (*t).dwNumEntries as usize;
                let first = (*t).table.as_ptr();
                for i in 0..n {
                    let r: &MIB_TCP6ROW_OWNER_PID = &*first.add(i);
                    out.push(Row {
                        state: r.dwState,
                        local: SocketAddr::new(
                            IpAddr::V6(Ipv6Addr::from(r.ucLocalAddr)),
                            port(r.dwLocalPort),
                        ),
                        remote: SocketAddr::new(
                            IpAddr::V6(Ipv6Addr::from(r.ucRemoteAddr)),
                            port(r.dwRemotePort),
                        ),
                        pid: r.dwOwningPid,
                    });
                }
            }
        }
        Ok(out)
    }

    /// The same address, an IPv4-mapped IPv6 one taken as its IPv4.
    fn same(a: SocketAddr, b: SocketAddr) -> bool {
        a.port() == b.port() && a.ip().to_canonical() == b.ip().to_canonical()
    }

    /// The process listening on `addr` (an exact match, else one listening on every
    /// address of the family on that port); `None`: nothing listens there.
    pub fn listener_pid(addr: SocketAddr) -> io::Result<Option<u32>> {
        let rows = rows()?;
        let listening = rows.iter().filter(|r| r.state == LISTEN);
        let exact = listening.clone().find(|r| same(r.local, addr));
        let any = listening
            .clone()
            .find(|r| r.local.port() == addr.port() && r.local.ip().is_unspecified());
        Ok(exact.or(any).map(|r| r.pid))
    }

    /// The process holding the connected end `peer` of a connection to this machine (the
    /// other end of a socket a server here accepted from `peer`); `None`: not found.
    pub fn connection_pid(peer: SocketAddr) -> io::Result<Option<u32>> {
        Ok(rows()?
            .into_iter()
            .find(|r| r.state == ESTABLISHED && same(r.local, peer) && r.remote.port() != 0)
            .map(|r| r.pid))
    }
}
