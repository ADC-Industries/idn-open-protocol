//! The clean-up: what is older than the site keeps goes, in small writes.

use super::transmissions::forget;
use super::*;

/// Whether a record is old by `old`; none when it can't be read as a `T`. (One that can't be is
/// kept, whatever its age: a newer version may have written it, or its bytes are damaged.)
pub(super) fn judged<T: serde::de::DeserializeOwned>(
    old: impl Fn(&T) -> bool,
) -> impl Fn(&[u8]) -> Option<bool> {
    move |v| serde_json::from_slice::<T>(v).ok().map(|x| old(&x))
}

impl Store {
    /// Forgets messages, transmissions (with all that is theirs), SOS records and notes older
    /// than `before_ms` (protected transmissions stay, and so does a record that can't be
    /// read, [`Store::records_unread`]): the transmissions' ids and their objects
    /// (their files are the caller's to delete; their objects are marked to be
    /// removed, [`Store::clip_deletes`], in the same write). An error part-way leaves what
    /// went before it gone: [`Store::prune_batches`] tells each as it goes.
    pub fn prune(&self, before_ms: i64) -> io::Result<Vec<(u64, Option<ClipAt>)>> {
        let mut all = Vec::new();
        self.prune_batches(before_ms, Numbers::ALL, |gone| {
            all.extend(gone);
            true
        })?;
        Ok(all)
    }

    /// [`prune`](Self::prune), [`PRUNE_BATCH`] records a write, so what else is written
    /// waits for one of them alone, and of those below `numbers` alone ([`Ages::older_than`]).
    /// `each` is told the transmissions gone after each write
    /// of theirs (and none, before each of the other records'), and says whether to go on;
    /// what is left when it says no is the next call's.
    pub(crate) fn prune_batches(
        &self,
        before_ms: i64,
        numbers: Numbers,
        mut each: impl FnMut(Vec<(u64, Option<ClipAt>)>) -> bool,
    ) -> io::Result<()> {
        self.flush()?;
        let old = judged(|x: &Transmission| {
            x.end_ms < before_ms && !x.protected && x.id < numbers.transmissions
        });
        for batch in self.keys_of(TRANSMISSIONS, &old)?.chunks(PRUNE_BATCH) {
            let gone = self.kv.write(|w| {
                let mut gone = Vec::with_capacity(batch.len());
                for &id in batch {
                    // (Protected, or removed, since it was looked up.)
                    if w.get(TRANSMISSIONS, &id)?.and_then(|v| old(&v)) == Some(true) {
                        gone.push((id, forget(w, id)?.and_then(|t| t.clip())));
                    }
                }
                Ok(gone)
            })?;
            self.here.forget(gone.iter().map(|(id, _)| *id));
            if !each(gone) {
                return Ok(());
            }
        }
        let mut go = || each(Vec::new());
        let message = judged(|x: &Message| x.time_ms < before_ms && x.seq < numbers.messages);
        let sos = judged(|x: &SosRecord| {
            x.ack_ms.unwrap_or(x.time_ms).max(x.time_ms) < before_ms && x.key < numbers.sos
        });
        let note = judged(|x: &Note| {
            x.end_ms.unwrap_or(x.at_ms).max(x.at_ms) < before_ms && x.id < numbers.notes
        });
        self.prune_table(MESSAGES, message, &mut go)?;
        self.prune_table(SOS_LOG, sos, &mut go)?;
        self.prune_table(NOTES, note, &mut go)?;
        Ok(())
    }

    /// The records the retention couldn't read and so left where they are, whatever their age,
    /// at its last look at each table.
    pub fn records_unread(&self) -> u64 {
        self.unread.lock_ok().values().sum()
    }

    /// The keys of `t`'s records that `old` says yes to; those it can't read are counted, and
    /// said when they are more than before. (A read: no write waits for it.)
    fn keys_of<K: idn_store::KeyCodec + ?Sized>(
        &self,
        t: Table<K, [u8]>,
        old: impl Fn(&[u8]) -> Option<bool>,
    ) -> io::Result<Vec<K::Owned>> {
        let mut keys = Vec::new();
        let mut unread = 0u64;
        self.kv.read(|r| {
            r.scan(t, .., false, |k, v| {
                match old(&v) {
                    Some(true) => keys.push(k),
                    Some(false) => {}
                    None => unread += 1,
                }
                Ok(true)
            })
        })?;
        let before = self.unread.lock_ok().insert(t.name(), unread).unwrap_or(0);
        if unread > before {
            crate::log_as(
                self.log_name.as_deref(),
                &format!(
                    "voice: {unread} records in the table {} can't be read (damaged, or written \
                     by a newer version): the retention leaves them where they are",
                    t.name()
                ),
            );
        }
        Ok(keys)
    }

    /// Removes `t`'s records that `old` says yes to, [`PRUNE_BATCH`] a write, while `go`
    /// (asked before each) says so; how many went.
    pub(super) fn prune_table<K: idn_store::KeyCodec + ?Sized>(
        &self,
        t: Table<K, [u8]>,
        old: impl Fn(&[u8]) -> Option<bool>,
        go: &mut dyn FnMut() -> bool,
    ) -> io::Result<u64> {
        let mut n = 0;
        for batch in self.keys_of(t, &old)?.chunks(PRUNE_BATCH) {
            if !go() {
                break;
            }
            n += self.kv.write(|w| {
                let mut n = 0u64;
                for k in batch {
                    let k = <K::Owned as std::borrow::Borrow<K>>::borrow(k);
                    // (Written again since it was looked up: an SOS pressed again.)
                    if w.get(t, k)?.and_then(|v| old(&v)) == Some(true) {
                        w.remove(t, k)?;
                        n += 1;
                    }
                }
                Ok(n)
            })?;
        }
        Ok(n)
    }
}
