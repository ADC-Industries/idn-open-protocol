//! The clean-up: what is older than the site keeps goes, in small writes.

use super::transmissions::forget;
use super::*;

impl Store {
    /// Forgets messages, transmissions (with all that is theirs), SOS records and notes older
    /// than `before_ms` (protected transmissions stay): the transmissions' ids and their objects
    /// (their files are the caller's to delete; their objects are marked to be
    /// removed, [`Store::clip_deletes`], in the same write). An error part-way leaves what
    /// went before it gone: [`Store::prune_batches`] tells each as it goes.
    pub fn prune(&self, before_ms: i64) -> io::Result<Vec<(u64, Option<ClipAt>)>> {
        let mut all = Vec::new();
        self.prune_batches(before_ms, |gone| {
            all.extend(gone);
            true
        })?;
        Ok(all)
    }

    /// [`prune`](Self::prune), [`PRUNE_BATCH`] records a write, so what else is written
    /// waits for one of them alone. `each` is told the transmissions gone after each write
    /// of theirs (and none, before each of the other records'), and says whether to go on;
    /// what is left when it says no is the next call's.
    pub(crate) fn prune_batches(
        &self,
        before_ms: i64,
        mut each: impl FnMut(Vec<(u64, Option<ClipAt>)>) -> bool,
    ) -> io::Result<()> {
        self.flush()?;
        // (A record that doesn't read as a transmission is kept: it names no file.)
        let old = |v: &[u8]| {
            serde_json::from_slice::<Transmission>(v)
                .is_ok_and(|x| x.end_ms < before_ms && !x.protected)
        };
        for batch in self.keys_of(TRANSMISSIONS, old)?.chunks(PRUNE_BATCH) {
            let gone = self.kv.write(|w| {
                let mut gone = Vec::with_capacity(batch.len());
                for &id in batch {
                    // (Protected, or removed, since it was looked up.)
                    if w.get(TRANSMISSIONS, &id)?.is_some_and(|v| old(&v)) {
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
        let message =
            |v: &[u8]| serde_json::from_slice::<Message>(v).map_or(true, |x| x.time_ms < before_ms);
        let sos = |v: &[u8]| {
            serde_json::from_slice::<SosRecord>(v).map_or(true, |x| {
                x.ack_ms.unwrap_or(x.time_ms).max(x.time_ms) < before_ms
            })
        };
        let note = |v: &[u8]| {
            serde_json::from_slice::<Note>(v).map_or(true, |x| {
                x.end_ms.unwrap_or(x.at_ms).max(x.at_ms) < before_ms
            })
        };
        self.prune_table(MESSAGES, message, &mut go)?;
        self.prune_table(SOS_LOG, sos, &mut go)?;
        self.prune_table(NOTES, note, &mut go)?;
        Ok(())
    }

    /// The keys of `t`'s records that `old` says yes to. (A read: no write waits for it.)
    fn keys_of<K: idn_store::KeyCodec + ?Sized>(
        &self,
        t: Table<K, [u8]>,
        old: impl Fn(&[u8]) -> bool,
    ) -> io::Result<Vec<K::Owned>> {
        let mut keys = Vec::new();
        self.kv.read(|r| {
            r.scan(t, .., false, |k, v| {
                if old(&v) {
                    keys.push(k);
                }
                Ok(true)
            })
        })?;
        Ok(keys)
    }

    /// Removes `t`'s records that `old` says yes to, [`PRUNE_BATCH`] a write, while `go`
    /// (asked before each) says so; how many went.
    pub(super) fn prune_table<K: idn_store::KeyCodec + ?Sized>(
        &self,
        t: Table<K, [u8]>,
        old: impl Fn(&[u8]) -> bool,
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
                    if w.get(t, k)?.is_some_and(|v| old(&v)) {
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
