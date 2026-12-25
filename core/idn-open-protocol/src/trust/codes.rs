//! One-time codes a person types, one way for all of them: a site's join codes (§E.10.10,
//! checked through SPAKE2), a relay's pairing codes (idn-node.md §N.42.3), and what
//! else issues a short code to type. Six digits, good for [`CODE_LIFE`], burned after
//! [`CODE_TRIES`] wrong tries, checked in constant time; and the wrong tries counted by
//! address ([`AddressFails`]), an address with too many refused for a while.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::time::Duration;

/// Digits in a code.
pub const CODE_DIGITS: usize = 6;
/// How long a code is good for.
pub const CODE_LIFE: Duration = Duration::from_secs(600);
/// Wrong tries a code takes before it is burned.
pub const CODE_TRIES: u32 = 5;
/// Failed code tries from one address within [`ADDRESS_WINDOW`] before that address is
/// refused codes for the rest of the window.
pub const ADDRESS_FAILS: usize = 10;
/// See [`ADDRESS_FAILS`].
pub const ADDRESS_WINDOW: Duration = Duration::from_secs(600);
/// Addresses whose failed tries are kept at once; full, the one that failed longest ago
/// is let go (skipping new ones would turn the limit off for everyone once full).
const MAX_ADDRESSES: usize = 4096;

/// A typed code as kept: [`CODE_DIGITS`] digits, spaces dropped (`"482 913"` →
/// `"482913"`); `None` if it isn't that.
pub fn normalize(typed: &str) -> Option<String> {
    let bare: String = typed.chars().filter(|c| !c.is_whitespace()).collect();
    (bare.len() == CODE_DIGITS && bare.bytes().all(|b| b.is_ascii_digit())).then_some(bare)
}

/// One code: its digits, when it ends (Unix milliseconds) and the wrong tries it has left.
#[derive(Clone, PartialEq, Eq)]
pub struct OneTimeCode {
    /// The digits.
    pub code: String,
    /// When it ends, Unix milliseconds.
    pub expires_ms: u64,
    /// Wrong tries left; none: burned.
    pub tries: u32,
}

impl std::fmt::Debug for OneTimeCode {
    /// Secrets never shown.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // (Every field named: a new one is weighed here.)
        let Self {
            code: _,
            expires_ms,
            tries,
        } = self;
        f.debug_struct("OneTimeCode")
            .field("code", &idn_common::secret::Hidden)
            .field("expires_ms", expires_ms)
            .field("tries", tries)
            .finish()
    }
}

impl OneTimeCode {
    /// A new random code, good for `life` from `now_ms`, with [`CODE_TRIES`] tries.
    pub fn new(now_ms: u64, life: Duration) -> OneTimeCode {
        OneTimeCode {
            code: crate::random::code_digits(CODE_DIGITS),
            expires_ms: now_ms.saturating_add(life.as_millis() as u64),
            tries: CODE_TRIES,
        }
    }

    /// Still good at `now_ms`: not ended, not burned.
    pub fn live(&self, now_ms: u64) -> bool {
        self.expires_ms > now_ms && self.tries > 0
    }

    /// Whether `typed` is this code (spaces aside; constant time) while it is
    /// [`live`](Self::live); a wrong one takes a try. The caller drops a code that
    /// matched (single use).
    pub fn check(&mut self, typed: &str, now_ms: u64) -> bool {
        if !self.live(now_ms) {
            return false;
        }
        let right = super::proto::same_code(typed, &self.code);
        if !right {
            self.take_try();
        }
        right
    }

    /// One try taken (an exchange that checks the code elsewhere starting against it).
    pub fn take_try(&mut self) {
        self.tries = self.tries.saturating_sub(1);
    }

    /// A try given back (the exchange matched another code).
    pub fn give_back(&mut self) {
        self.tries = (self.tries + 1).min(CODE_TRIES);
    }
}

/// Failed code tries by address, an IPv6 address by its /64 (one host may take a new one
/// in it for each try; [`crate::access::limits::address_key`]): their times (Unix seconds),
/// the last window's. Its limits are [`ADDRESS_FAILS`] in [`ADDRESS_WINDOW`] unless set
/// ([`with_limits`](Self::with_limits)). A try is either noted when it failed
/// ([`note`](Self::note)), or counted before it is checked and taken back when it was
/// right ([`reserve`](Self::reserve), [`settle`](Self::settle)): then tries made at once
/// can't pass the limit together.
#[derive(Debug)]
pub struct AddressFails {
    fails: BTreeMap<IpAddr, Vec<u64>>,
    most: usize,
    window: u64,
}

impl Default for AddressFails {
    fn default() -> Self {
        AddressFails::with_limits(ADDRESS_FAILS, ADDRESS_WINDOW)
    }
}

/// A try counted by [`AddressFails::reserve`]: [`AddressFails::settle`] takes it back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reserved {
    addr: IpAddr,
    at: u64,
}

impl AddressFails {
    /// Refusing an address after `most` failed tries within `window` (at least one of
    /// each).
    pub fn with_limits(most: usize, window: Duration) -> AddressFails {
        let mut f = AddressFails {
            fails: BTreeMap::new(),
            most: 1,
            window: 1,
        };
        f.set_limits(most, window);
        f
    }

    /// New limits (a setting changed): the tries counted so far kept.
    pub fn set_limits(&mut self, most: usize, window: Duration) {
        self.most = most.max(1);
        self.window = window.as_secs().max(1);
    }

    /// Seconds until `addr` may try a code again, if it is refused now (`now`: Unix
    /// seconds).
    pub fn limited(&mut self, addr: Option<IpAddr>, now: u64) -> Option<u64> {
        let window = self.window;
        let addr = crate::access::limits::address_key(addr?);
        let f = self.fails.get_mut(&addr)?;
        f.retain(|t| now < t + window);
        if f.is_empty() {
            self.fails.remove(&addr);
            return None;
        }
        (f.len() >= self.most).then(|| f[0] + window - now)
    }

    /// Addresses with failed tries kept (tests).
    #[cfg(test)]
    pub(crate) fn addresses(&self) -> usize {
        self.fails.len()
    }

    /// A failed try from `addr` at `now` (Unix seconds).
    pub fn note(&mut self, addr: Option<IpAddr>, now: u64) {
        let Some(addr) = addr.map(crate::access::limits::address_key) else {
            return;
        };
        let window = self.window;
        if self.fails.len() >= MAX_ADDRESSES && !self.fails.contains_key(&addr) {
            self.fails
                .retain(|_, f| f.last().is_some_and(|t| now < t + window));
            while self.fails.len() >= MAX_ADDRESSES {
                let Some(oldest) = self
                    .fails
                    .iter()
                    .min_by_key(|(_, f)| f.last().copied().unwrap_or(0))
                    .map(|(a, _)| *a)
                else {
                    break;
                };
                self.fails.remove(&oldest);
            }
        }
        let f = self.fails.entry(addr).or_default();
        f.push(now);
        if f.len() > self.most {
            f.remove(0);
        }
    }

    /// A try from `addr` at `now` (Unix seconds) counted as failed before it is checked:
    /// `Err(seconds to wait)` when the address is refused now.
    pub fn reserve(&mut self, addr: IpAddr, now: u64) -> Result<Reserved, u64> {
        if let Some(wait) = self.limited(Some(addr), now) {
            return Err(wait);
        }
        self.note(Some(addr), now);
        Ok(Reserved {
            addr: crate::access::limits::address_key(addr),
            at: now,
        })
    }

    /// The try `r` was right: it isn't counted (the address's other failed ones still are).
    pub fn settle(&mut self, r: Reserved) {
        if let Some(f) = self.fails.get_mut(&r.addr) {
            if let Some(i) = f.iter().rposition(|t| *t == r.at) {
                f.remove(i);
            }
            if f.is_empty() {
                self.fails.remove(&r.addr);
            }
        }
    }

    /// Addresses with no failed try in the window forgotten (from a periodic tick).
    pub fn prune(&mut self, now: u64) {
        let window = self.window;
        self.fails
            .retain(|_, f| f.last().is_some_and(|t| now < t + window));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_code_is_single_try_counted_and_ends() {
        let mut c = OneTimeCode::new(1_000, CODE_LIFE);
        assert_eq!(c.code.len(), CODE_DIGITS);
        assert!(normalize(&c.code).is_some());
        let wrong = if c.code == "000000" {
            "111111"
        } else {
            "000000"
        };
        for left in (1..CODE_TRIES).rev() {
            assert!(!c.check(wrong, 2_000));
            assert_eq!(c.tries, left);
        }
        let right = c.code.clone();
        let spaced = format!("{} {}", &right[..3], &right[3..]);
        assert!(c.check(&spaced, 2_000), "spaces aside");
        assert!(
            !c.check(&right, 1_000 + CODE_LIFE.as_millis() as u64),
            "ended"
        );
        assert!(!c.check(wrong, 2_000));
        assert!(!c.check(&right, 2_000), "burned");
        c.give_back();
        assert!(c.live(2_000));
        assert_eq!(normalize("48 29 13").as_deref(), Some("482913"));
        assert_eq!(normalize("48291"), None);
    }

    #[test]
    fn an_address_with_too_many_fails_waits() {
        let mut f = AddressFails::default();
        let a: IpAddr = "2001:db8::1".parse().unwrap();
        let same_64: IpAddr = "2001:db8::2".parse().unwrap();
        for _ in 0..ADDRESS_FAILS {
            assert_eq!(f.limited(Some(a), 100), None);
            f.note(Some(same_64), 100);
        }
        assert_eq!(f.limited(Some(a), 100), Some(ADDRESS_WINDOW.as_secs()));
        assert_eq!(f.limited(Some(a), 100 + ADDRESS_WINDOW.as_secs()), None);
        assert_eq!(f.limited(None, 100), None);
    }

    #[test]
    fn a_reserved_try_counts_until_settled() {
        let mut f = AddressFails::with_limits(2, Duration::from_secs(60));
        let a: IpAddr = "192.0.2.7".parse().unwrap();
        let first = f.reserve(a, 10).unwrap();
        let _second = f.reserve(a, 10).unwrap();
        // Two at once: the third is refused before either is checked.
        assert_eq!(f.reserve(a, 10), Err(60));
        f.settle(first);
        assert!(f.reserve(a, 11).is_ok());
        assert_eq!(f.reserve(a, 11), Err(59));
        f.prune(100);
        assert_eq!(f.addresses(), 0);
        assert!(f.reserve(a, 100).is_ok());
    }
}
