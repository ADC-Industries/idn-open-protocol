//! The device's address followed: when DHCP gives the
//! card it runs on another address, or the card came back as a new one with the same
//! address, the program starts again on it.

use idn_common::net::Link;
use std::net::Ipv4Addr;

/// The card an address is on, by its MAC, name (an alias's base name) and number.
pub struct Card {
    mac: Option<[u8; 6]>,
    name: String,
    /// The system's number for it, another each time a card is plugged in (`None` where it
    /// isn't known).
    index: Option<u32>,
}

/// What became of the card's address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    /// The card has another address: a new one from DHCP.
    Moved,
    /// The address is there, on a card that isn't the one the sockets were made on.
    Replugged,
}

/// A link's card: an alias's (`eth0:1`) is its base name.
fn base(name: &str) -> &str {
    name.split(':').next().unwrap_or("")
}

/// The system's number for the card `name`.
#[cfg(unix)]
fn index_of(name: &str) -> Option<u32> {
    let name = std::ffi::CString::new(name).ok()?;
    // SAFETY: a string ended by a zero, only read.
    let n = unsafe { libc::if_nametoindex(name.as_ptr()) };
    (n != 0).then_some(n)
}

/// Not asked for here: Windows gives a card that comes back the number it had.
#[cfg(not(unix))]
fn index_of(_name: &str) -> Option<u32> {
    None
}

impl Card {
    /// The card that has `ip` now.
    pub fn of(ip: Ipv4Addr) -> Option<Card> {
        idn_common::net::links()
            .into_iter()
            .find(|l| l.addr == ip)
            .map(|l| {
                let name = base(&l.name).to_owned();
                Card {
                    mac: l.mac,
                    index: index_of(&name),
                    name,
                }
            })
    }

    /// What became of the card's address `ip`, when the program has to start again.
    /// `given`: the address is the person's choice, so another one isn't taken for it.
    pub fn changed(&self, ip: Ipv4Addr, given: bool) -> Option<Change> {
        self.changed_in(ip, given, &idn_common::net::links(), index_of)
    }

    /// Moved: `ip` is gone and this card has another address. Gone
    /// with none (the cable out, the switch restarting): not moved, the old binding works
    /// again when the address comes back (it once restarted on Wi-Fi or a container
    /// bridge, for good).
    ///
    /// Replugged: `ip` is on a card with another number (a USB card out and in again, its
    /// driver loaded again). The system forgot the groups joined and the way out set on the
    /// one that went, so the device was neither found nor heard. Only once the address is
    /// back: before, there is nothing to start on.
    fn changed_in(
        &self,
        ip: Ipv4Addr,
        given: bool,
        links: &[Link],
        index_of: impl Fn(&str) -> Option<u32>,
    ) -> Option<Change> {
        if let Some(l) = links.iter().find(|l| l.addr == ip) {
            let now = index_of(base(&l.name));
            return (now.is_some() && self.index.is_some() && now != self.index)
                .then_some(Change::Replugged);
        }
        let moved = !given
            && links.iter().any(|l| {
                l.up && (self.mac.is_some() && l.mac == self.mac || base(&l.name) == self.name)
            });
        moved.then_some(Change::Moved)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(name: &str, addr: Ipv4Addr, mac: u8) -> Link {
        Link {
            name: name.into(),
            addr,
            prefix: 24,
            multicast: true,
            up: true,
            speed_mbps: None,
            physical: true,
            wireless: false,
            mac: Some([mac; 6]),
        }
    }

    #[test]
    fn a_card_moved_or_replugged_starts_it_again_a_pulled_cable_doesnt() {
        let ip = Ipv4Addr::new(10, 0, 0, 7);
        let new = Ipv4Addr::new(10, 0, 0, 99);
        let card = Card {
            mac: Some([1; 6]),
            name: "eth1".into(),
            index: Some(4),
        };
        let wifi = link("wlan0", Ipv4Addr::new(192, 168, 1, 5), 9);
        let on = |links: &[Link], given: bool, index: u32| {
            card.changed_in(ip, given, links, |_| Some(index))
        };
        let same = [wifi.clone(), link("eth1:2", ip, 1)];
        assert_eq!(on(&same, false, 4), None);
        // The cable out: its address gone, none in its place.
        assert_eq!(on(std::slice::from_ref(&wifi), false, 4), None);
        // Another address from DHCP; not where the address was given.
        assert_eq!(on(&[link("eth1", new, 1)], false, 4), Some(Change::Moved));
        assert_eq!(on(&[link("eth1", new, 1)], true, 4), None);
        // The same address on the card plugged in again, given or not.
        assert_eq!(on(&same, false, 11), Some(Change::Replugged));
        assert_eq!(on(&same, true, 11), Some(Change::Replugged));
        // No number known: nothing to go by.
        assert_eq!(card.changed_in(ip, false, &same, |_| None), None);
    }
}
