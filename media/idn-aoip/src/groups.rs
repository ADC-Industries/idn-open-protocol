//! A multicast flow's group checked and held before it sends (§2.6): another group when
//! someone holds it.

use idn_aoip_device::server::Server;
use idn_common::sync::LockOk as _;
use std::collections::{BTreeMap, VecDeque};
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::sync::mpsc::Sender;

/// What the groups' thread is asked, in order: flow `n`'s group checked and held
/// ([`claim`]), or let go (the flow deleted).
pub enum Ask {
    Claim(u16),
    Release(u16),
}

/// Takes `ask` in: a flow to claim waits its turn, once however often it is asked for, and
/// one let go no longer waits. Gives the flow let go, whose group is let go at once.
/// (Each ask carried out in turn, a flow deleted and made again many times was checked as
/// often, seconds each, and held up every other.)
fn take(waiting: &mut VecDeque<u16>, ask: Ask) -> Option<u16> {
    match ask {
        Ask::Claim(n) => {
            if !waiting.contains(&n) {
                waiting.push_back(n);
            }
            None
        }
        Ask::Release(n) => {
            waiting.retain(|w| *w != n);
            Some(n)
        }
    }
}

/// The thread that checks and holds the multicast flows' groups, one flow at a time: a
/// check waits for answers (2.4 s, longer when the group is taken), which on the main
/// loop held up every other flow's start meanwhile. It ends when the
/// sender is dropped: its handle is to look at, not to wait for before that.
pub fn spawn(
    server: Arc<Server>,
    ip: Ipv4Addr,
    start_tx: impl Fn(usize) + Send + 'static,
) -> std::io::Result<(Sender<Ask>, std::thread::JoinHandle<()>)> {
    let (tx, rx) = std::sync::mpsc::channel();
    let thread = std::thread::Builder::new()
        .name("idn-aoip-groups".into())
        .spawn(move || {
            let mut held: BTreeMap<u16, Ipv4Addr> = BTreeMap::new();
            let mut waiting = VecDeque::new();
            loop {
                // What was asked meanwhile first; with no flow waiting, the next ask.
                let next = if waiting.is_empty() {
                    match rx.recv() {
                        Ok(ask) => Some(ask),
                        Err(_) => return,
                    }
                } else {
                    None
                };
                for ask in next.into_iter().chain(rx.try_iter()) {
                    if let Some(g) = take(&mut waiting, ask).and_then(|n| held.remove(&n)) {
                        server.release(g);
                    }
                }
                if let Some(n) = waiting.pop_front() {
                    claim(&server, ip, n, &mut held, &start_tx);
                }
            }
        })?;
    Ok((tx, thread))
}

/// Flow `n`'s group checked on the interface `ip` (moved while another device holds it),
/// held, the flow marked held (announced from then on) and started (`start_tx`).
pub fn claim(
    server: &Server,
    ip: Ipv4Addr,
    n: u16,
    held: &mut BTreeMap<u16, Ipv4Addr>,
    start_tx: &dyn Fn(usize),
) {
    let i = usize::from(n) - 1;
    let Some(mut group) = server
        .device
        .lock_ok()
        .tx_flows
        .flows
        .get(i)
        .and_then(|f| f.as_ref())
        .map(|f| f.to.0)
    else {
        return;
    };
    for k in 0..5u32 {
        if !idn_aoip_device::mdns::group_taken(ip, group) {
            break;
        }
        let id = server.device.lock_ok().identity.device_id;
        let seed = u32::from_be_bytes([id[4], id[5], id[6], id[7]])
            ^ (u32::from(n) << 8)
            ^ (k + 1).wrapping_mul(0x9E37_79B9);
        let next = idn_aoip_device::flows::pick_group(seed);
        println!("multicast flow {n}: {group} is held by another device; {next} instead");
        group = next;
        if let Some(f) = server
            .device
            .lock_ok()
            .tx_flows
            .flows
            .get_mut(i)
            .and_then(|f| f.as_mut())
        {
            f.to.0 = group;
        }
    }
    server.reserve(group);
    // Checked again with it held (§2.6 step 3): two devices that
    // picked one group at once both see the other; this one moves.
    if idn_aoip_device::mdns::group_taken(ip, group) {
        server.release(group);
        let id = server.device.lock_ok().identity.device_id;
        let next = idn_aoip_device::flows::pick_group(
            u32::from_be_bytes([id[4], id[5], id[6], id[7]]) ^ (u32::from(n) << 8) ^ 0x5bd1_e995,
        );
        println!("multicast flow {n}: {group} taken meanwhile; {next} instead");
        group = next;
        if let Some(f) = server
            .device
            .lock_ok()
            .tx_flows
            .flows
            .get_mut(i)
            .and_then(|f| f.as_mut())
        {
            f.to.0 = group;
        }
        server.reserve(group);
    }
    held.insert(n, group);
    if let Some(f) = server
        .device
        .lock_ok()
        .tx_flows
        .flows
        .get_mut(i)
        .and_then(|f| f.as_mut())
    {
        f.held = true;
    }
    start_tx(i);
    server.announce();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A flow made and deleted again and again waits once, or not at all once deleted, and
    /// keeps nobody else's place.
    #[test]
    fn a_flow_waits_once() {
        let mut waiting = VecDeque::new();
        for _ in 0..100 {
            assert_eq!(take(&mut waiting, Ask::Claim(1)), None);
            assert_eq!(take(&mut waiting, Ask::Release(1)), Some(1));
        }
        assert!(waiting.is_empty());
        take(&mut waiting, Ask::Claim(1));
        take(&mut waiting, Ask::Claim(2));
        take(&mut waiting, Ask::Claim(1));
        assert_eq!(waiting, [1, 2]);
        // Deleted and made anew: behind the others.
        take(&mut waiting, Ask::Release(1));
        take(&mut waiting, Ask::Claim(1));
        assert_eq!(waiting, [2, 1]);
    }
}
