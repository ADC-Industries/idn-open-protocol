//! The places on the sample timeline of the sound a receiver gets: a block's own, and for
//! a source that gives none a count of its samples (`idn_sound::counted`), one for each
//! source.

use idn_open_protocol::input::AudioIn;
use idn_sound::counted::{Counted, stamp_of};
use idn_sound::time::{Account, Ns};
use std::collections::BTreeMap;

/// The counts of a receiver's sources. See the module's text.
#[derive(Default)]
pub struct Places(BTreeMap<String, Counted>);

impl Places {
    /// The place of block `a` of `source`, which arrived at `now`. The blocks of one source
    /// come one at a time. Takes memory at a source's first block without a place.
    pub fn of(&mut self, source: &str, a: &AudioIn, now: Ns) -> Account {
        if let Some(account) = a.account {
            return account;
        }
        let len = a.channels.iter().map(Vec::len).min().unwrap_or(0);
        let stamp = stamp_of(a.header.timestamp);
        // (Its name copied only the first time.)
        let counted = match self.0.get_mut(source) {
            Some(counted) => counted,
            None => self.0.entry(source.to_owned()).or_default(),
        };
        counted.account(stamp, a.header.sample_rate, len, now)
    }

    /// `source` was connected to again: it may be another program by now, whose sound lies
    /// otherwise against its stamps ([`Counted::another_connection`]).
    pub fn connected(&mut self, source: &str) {
        if let Some(counted) = self.0.get_mut(source) {
            counted.another_connection();
        }
    }

    /// `source` is no longer received: heard again, its count begins anew.
    pub fn gone(&mut self, source: &str) {
        self.0.remove(source);
    }
}
