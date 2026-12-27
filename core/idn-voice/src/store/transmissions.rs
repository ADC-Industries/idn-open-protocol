//! The recordings' index: transmissions written, read, picked, changed and removed, their
//! waveforms with them.

use super::bucket::{forget_upload, owe_removal};
use super::transcripts::transcripts_of_key;
use super::writer::ENTRY_SIZE;
use super::*;
use std::collections::BTreeMap;

impl Transmission {
    /// Who talked ([`crate::hub::Who::key`]).
    pub fn from_key(&self) -> &str {
        self.from_id.as_deref().unwrap_or(&self.from)
    }

    /// Its object, once it was sent.
    pub fn clip(&self) -> Option<ClipAt> {
        self.object.clone().map(|key| ClipAt {
            key,
            place: self.place.clone(),
        })
    }

    /// As a channel's members are given it: without its waveform (up to 200 kB each; a
    /// long list passed the 4 MiB a message may have), where it lies in the site's bucket
    /// and who protected it, which are the administrators'.
    pub fn for_members(self) -> Transmission {
        Transmission {
            peaks: None,
            object: None,
            object_bytes: None,
            place: None,
            protected_by: None,
            ..self
        }
    }

    /// [`for_members`](Self::for_members) for a guest, who is told names alone: without the
    /// lasting ids of who talked, and of whose conversation it is.
    pub fn for_guests(self) -> Transmission {
        Transmission {
            from_id: None,
            handset_id: None,
            conversation: None,
            ..self.for_members()
        }
    }
}

/// Recording `id` forgotten: its entry, its waveform, its transcripts and its mark to be sent
/// to the bucket; its object there, if it has one, is marked to be removed. What it was, if
/// it was there (and its entry can be read). Every table that belongs to a recording is
/// cleared here, whichever way it goes. (Its file is the caller's.)
pub(super) fn forget(w: &idn_store::Write<'_>, id: u64) -> io::Result<Option<Transmission>> {
    let gone = w
        .remove(TRANSMISSIONS, &id)?
        .and_then(|v| serde_json::from_slice::<Transmission>(&v).ok());
    forget_upload(w, id)?;
    let (lo, hi) = transcripts_of_key(id);
    w.remove_range(TRANSCRIPTS, lo.as_slice()..hi.as_slice())?;
    w.remove(PEAKS, &id)?;
    if let Some(at) = gone.as_ref().and_then(Transmission::clip) {
        owe_removal(w, &at)?;
    }
    Ok(gone)
}

/// Transmission `id`'s entry changed: what it is now, or none when there is none.
pub(super) fn change(
    w: &idn_store::Write<'_>,
    id: u64,
    f: impl FnOnce(&mut Transmission),
) -> io::Result<Option<Transmission>> {
    let Some(mut t) = w
        .get(TRANSMISSIONS, &id)?
        .and_then(|v| serde_json::from_slice::<Transmission>(&v).ok())
    else {
        return Ok(None);
    };
    f(&mut t);
    let v = serde_json::to_vec(&t).map_err(db_err)?;
    w.insert(TRANSMISSIONS, &id, v.as_slice())?;
    Ok(Some(t))
}

/// `t` with its waveform: the one kept by itself, else its entry's own.
fn with_peaks(r: &idn_store::Read<'_>, t: &mut Transmission) -> io::Result<()> {
    let kept = r
        .get(PEAKS, &t.id)?
        .and_then(|v| serde_json::from_slice::<Peaks>(&v).ok());
    if kept.is_some() {
        t.peaks = kept;
    }
    Ok(())
}

impl Store {
    // ---- transmissions

    /// A transmission's number, given at once (written down with it).
    pub fn next_transmission(&self) -> io::Result<u64> {
        Ok(self.next_transmission.fetch_add(1, Ordering::Relaxed))
    }

    /// A transmission, written down by the writer.
    pub fn put_transmission(&self, t: &Transmission) -> io::Result<()> {
        let entry = Entry::Transmission(Box::new(t.clone()));
        let size = entry.size();
        if !self.room_kept(size, "a recording's entry") {
            return Err(db_err("too much waits for the store"));
        }
        self.hand(Job::Entry(entry, size));
        Ok(())
    }

    /// A transmission whose recording is still being written: `wait` runs on a thread of its
    /// own (never under the hub's lock, nor on the store's writer), waits for the file and
    /// gives the transmission to keep, or none (its file couldn't be made). What reads
    /// transmissions waits for it as for every write handed in before, so a recording is
    /// listed only once its file is.
    pub fn put_transmission_when_recorded(
        &self,
        wait: impl FnOnce() -> Option<Transmission> + Send + 'static,
    ) {
        // (With no room its file is waited for all the same, and left without an entry.)
        let size = self
            .room_kept(ENTRY_SIZE, "a recording's entry")
            .then_some(ENTRY_SIZE);
        if let Some(ended) = self.ended.lock_ok().as_ref() {
            self.shared.file_ends();
            let _ = ended.send(Ended::Recorded(Box::new(wait), size));
        }
    }

    /// Transmission `id`; `Err` too when there is none written while entries still wait to
    /// be (it may be one of them).
    pub fn transmission(&self, id: u64) -> io::Result<Option<Transmission>> {
        let written = self.flush();
        match self.kv.read(|r| r.get(TRANSMISSIONS, &id))? {
            Some(v) => Ok(serde_json::from_slice(&v).ok()),
            None => written.map(|()| None),
        }
    }

    /// [`transmission`](Self::transmission), with its waveform if it has one.
    pub fn transmission_with_peaks(&self, id: u64) -> io::Result<Option<Transmission>> {
        let Some(mut t) = self.transmission(id)? else {
            return Ok(None);
        };
        self.kv.read(|r| with_peaks(r, &mut t))?;
        Ok(Some(t))
    }

    /// Every transmission's number, and whether its sound is in the site's bucket: read in
    /// one scan, for the files on disk to be held against. (An entry that can't be read
    /// counts, as one whose sound is on disk.) [`sounds_here`](Self::sounds_here) knows
    /// from now on.
    pub(crate) fn transmission_ids(&self) -> io::Result<BTreeMap<u64, bool>> {
        // (Held over the scan: what changes meanwhile is noted after it.)
        let mut here = self.here.0.lock_ok();
        let mut out = BTreeMap::new();
        self.kv.read(|r| {
            r.scan(TRANSMISSIONS, .., false, |id, v| {
                let sent =
                    serde_json::from_slice::<Transmission>(&v).is_ok_and(|t| t.object.is_some());
                out.insert(id, sent);
                Ok(true)
            })
        })?;
        let on_disk = out.iter().filter(|(_, sent)| !**sent);
        *here = Some(on_disk.map(|(id, _)| *id).collect());
        Ok(out)
    }

    /// The recordings whose sound is a file on this machine.
    pub fn sounds_here(&self) -> SoundsHere {
        self.here.clone()
    }

    /// No recording has a file on this machine at the start: nothing to read the entries for.
    pub(crate) fn no_sounds_here(&self) {
        *self.here.0.lock_ok() = Some(BTreeSet::new());
    }

    /// Transmissions that started at or after `since_ms` and match `keep`, oldest first, at
    /// most `n` (the newest).
    pub fn transmissions_since(
        &self,
        since_ms: i64,
        n: usize,
        keep: impl Fn(&Transmission) -> bool,
    ) -> io::Result<Vec<Transmission>> {
        let pick = Pick {
            since_ms,
            limit: n,
            ..Pick::default()
        };
        self.transmissions(&pick, keep)
    }

    /// The transmissions `pick` names that match `keep`: the newest [`Pick::limit`], in
    /// the order it asks. `keep` is asked in the scan, newest first, which stops at the
    /// limit or at one older than [`Pick::since_ms`] (ids grow with time).
    pub fn transmissions(
        &self,
        pick: &Pick,
        keep: impl Fn(&Transmission) -> bool,
    ) -> io::Result<Vec<Transmission>> {
        self.picked(pick, keep, false)
    }

    /// [`transmissions`](Self::transmissions), each with its waveform if it has one.
    pub fn transmissions_with_peaks(
        &self,
        pick: &Pick,
        keep: impl Fn(&Transmission) -> bool,
    ) -> io::Result<Vec<Transmission>> {
        self.picked(pick, keep, true)
    }

    fn picked(
        &self,
        pick: &Pick,
        keep: impl Fn(&Transmission) -> bool,
        peaks: bool,
    ) -> io::Result<Vec<Transmission>> {
        use std::ops::Bound;
        let _ = self.flush();
        let mut out = Vec::new();
        let below = pick
            .before_id
            .as_ref()
            .map_or(Bound::Unbounded, Bound::Excluded);
        self.kv.read(|r| {
            let mut looked = 0;
            r.scan(TRANSMISSIONS, (Bound::Unbounded, below), true, |_, v| {
                if looked >= pick.look_at {
                    return Ok(false);
                }
                looked += 1;
                let Ok(x) = serde_json::from_slice::<Transmission>(&v) else {
                    return Ok(true);
                };
                if x.start_ms < pick.since_ms {
                    return Ok(false);
                }
                if pick.until_ms.is_some_and(|u| x.start_ms >= u) || !keep(&x) {
                    return Ok(true);
                }
                out.push(x);
                Ok(out.len() < pick.limit)
            })?;
            // (In the same read, for those given only.)
            if peaks {
                for t in &mut out {
                    with_peaks(r, t)?;
                }
            }
            Ok(())
        })?;
        if !pick.newest_first {
            out.reverse();
        }
        Ok(out)
    }

    /// Forgets transmission `id`: what it was, if it was there. Its mark to be sent to the
    /// bucket, its waveform and its transcripts go with it, and its object there, if it has
    /// one, is marked to be removed ([`Store::clip_deletes`]), in the same write.
    pub fn remove_transmission(&self, id: u64) -> io::Result<Option<Transmission>> {
        self.flush()?;
        let gone = self.kv.write(|w| forget(w, id))?;
        self.here.forget([id]);
        Ok(gone)
    }

    /// Forgets transmission `id` as [`remove_transmission`](Self::remove_transmission)
    /// does, unless it is protected.
    pub fn remove_unprotected(&self, id: u64) -> io::Result<Removal> {
        self.flush()?;
        let done = self.kv.write(|w| {
            let Some(t) = w
                .get(TRANSMISSIONS, &id)?
                .and_then(|v| serde_json::from_slice::<Transmission>(&v).ok())
            else {
                return Ok(Removal::Missing);
            };
            if t.protected {
                return Ok(Removal::Protected);
            }
            forget(w, id)?;
            Ok(Removal::Gone(Box::new(t)))
        })?;
        if matches!(done, Removal::Gone(_)) {
            self.here.forget([id]);
        }
        Ok(done)
    }

    /// Changes transmission `id`'s entry in one write: what it is now, or none when there
    /// is none.
    fn change_transmission(
        &self,
        id: u64,
        f: impl FnOnce(&mut Transmission),
    ) -> io::Result<Option<Transmission>> {
        self.flush()?;
        self.kv.write(|w| change(w, id, f))
    }

    /// Transmission `id`'s waveform and loudness, worked out: the loudness kept in its entry,
    /// the waveform by itself, in one write (`false` when the entry is gone: nothing is kept
    /// then).
    pub fn set_analysis(
        &self,
        id: u64,
        peaks: Option<Peaks>,
        loudness_db: Option<f32>,
    ) -> io::Result<bool> {
        self.flush()?;
        self.kv.write(|w| {
            let noted = change(w, id, |t| {
                // (One the entry carried from before is out of date now.)
                t.peaks = None;
                t.loudness_db = loudness_db;
                t.analysed = true;
            })?;
            if noted.is_none() {
                return Ok(false);
            }
            match &peaks {
                Some(p) => {
                    let v = serde_json::to_vec(p).map_err(db_err)?;
                    w.insert(PEAKS, &id, v.as_slice())?;
                }
                None => {
                    w.remove(PEAKS, &id)?;
                }
            }
            Ok(true)
        })
    }

    /// Protects transmission `id` (`by` who, at what ms) or (none) unprotects it: its
    /// entry as it is now, or none when there is none.
    pub fn set_protected(
        &self,
        id: u64,
        by: Option<(&str, i64)>,
    ) -> io::Result<Option<Transmission>> {
        self.change_transmission(id, |t| match by {
            Some((who, ms)) => {
                t.protected = true;
                t.protected_by = Some(who.to_owned());
                t.protected_ms = Some(ms);
            }
            None => {
                t.protected = false;
                t.protected_by = None;
                t.protected_ms = None;
            }
        })
    }
}
