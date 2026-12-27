//! The recordings in the site's bucket (§V.7), as the store notes them: those still to be
//! sent, the objects still to be removed, and where each was put.

use super::*;

impl ClipAt {
    /// Its mark's value in [`CLIP_DELETES`].
    fn mark(&self) -> io::Result<Vec<u8>> {
        match &self.place {
            Some(p) => serde_json::to_vec(p).map_err(db_err),
            None => Ok(Vec::new()),
        }
    }

    /// Its mark's key: the object's, with the place after it (two places may hold an object
    /// of the same key, each to be removed). A key has no line break ([`crate::clips::safe_part`]).
    fn mark_key(&self) -> String {
        match &self.place {
            Some(p) => format!("{}\n{}\n{}", self.key, p.location, p.folder),
            None => self.key.clone(),
        }
    }
}

/// `at` marked to be removed.
pub(super) fn owe_removal(w: &idn_store::Write<'_>, at: &ClipAt) -> io::Result<()> {
    w.insert(CLIP_DELETES, at.mark_key().as_str(), at.mark()?.as_slice())
}

/// Where an upload's mark `v` says the recording was being put.
fn put_at(v: &[u8]) -> Option<ClipAt> {
    let (key, place) = serde_json::from_slice::<(String, Option<ClipPlace>)>(v).ok()?;
    Some(ClipAt { key, place })
}

/// Recording `id`, forgotten, isn't to be sent any more; what a try may have put is marked to
/// be removed. (An upload whose end the program didn't live to note stayed there for good.)
pub(super) fn forget_upload(w: &idn_store::Write<'_>, id: u64) -> io::Result<()> {
    match w.remove(CLIP_UPLOADS, &id)?.and_then(|v| put_at(&v)) {
        Some(at) => owe_removal(w, &at),
        None => Ok(()),
    }
}

impl Store {
    // ---- the site's bucket (§V.7)

    /// The recordings marked to be sent to the bucket, oldest first.
    pub fn clip_uploads(&self) -> io::Result<Vec<u64>> {
        let _ = self.flush();
        let mut out = Vec::new();
        self.kv.read(|r| {
            r.scan(CLIP_UPLOADS, .., false, |id, _| {
                out.push(id);
                Ok(true)
            })
        })?;
        Ok(out)
    }

    /// The objects marked to be removed, each with where it was put.
    pub fn clip_deletes(&self) -> io::Result<Vec<ClipAt>> {
        let mut out = Vec::new();
        self.kv.read(|r| {
            r.scan(CLIP_DELETES, .., false, |mark, v| {
                let key = mark.split('\n').next().unwrap_or_default().to_owned();
                let place = serde_json::from_slice(&v).ok();
                out.push(ClipAt { key, place });
                Ok(true)
            })
        })?;
        Ok(out)
    }

    /// Recording `id` is about to be put at `at`: noted with its mark to be sent, so its
    /// object is known though the program ends before its entry says so. One an earlier try
    /// was putting elsewhere (another setting, its channel's name since changed) is marked to
    /// be removed, in the same write.
    pub(crate) fn clip_upload_to(&self, id: u64, at: &ClipAt) -> io::Result<PutTo> {
        self.kv.write(|w| {
            if w.get(CLIP_DELETES, at.mark_key().as_str())?.is_some() {
                return Ok(PutTo::Wait);
            }
            // (Removed meanwhile: it is no longer marked.)
            let Some(before) = w.get(CLIP_UPLOADS, &id)? else {
                return Ok(PutTo::Go);
            };
            let v = serde_json::to_vec(&(&at.key, &at.place)).map_err(db_err)?;
            w.insert(CLIP_UPLOADS, &id, v.as_slice())?;
            match put_at(&before) {
                // (One with no place noted may be `at` itself, once there is a place.)
                Some(b) if b != *at && (b.place.is_some() || at.place.is_none()) => {
                    owe_removal(w, &b)?;
                    Ok(PutTo::Moved)
                }
                _ => Ok(PutTo::Go),
            }
        })
    }

    /// Transmission `id`'s sound was put at `at` (`bytes` long): its entry says so, the
    /// place too, and its mark to be sent is taken off, in one write. `false` when the entry is
    /// gone meanwhile (removed while it was sent): the object is marked to be removed
    /// then.
    pub fn set_object(&self, id: u64, at: &ClipAt, bytes: u64) -> io::Result<bool> {
        self.flush()?;
        let noted = self.kv.write(|w| {
            w.remove(CLIP_UPLOADS, &id)?;
            let found = w
                .get(TRANSMISSIONS, &id)?
                .and_then(|v| serde_json::from_slice::<Transmission>(&v).ok());
            let Some(mut t) = found else {
                owe_removal(w, at)?;
                return Ok(false);
            };
            t.object = Some(at.key.clone());
            t.object_bytes = Some(bytes);
            t.place = at.place.clone();
            let v = serde_json::to_vec(&t).map_err(db_err)?;
            w.insert(TRANSMISSIONS, &id, v.as_slice())?;
            Ok(true)
        })?;
        self.here.forget([id]);
        Ok(noted)
    }

    /// At most `n` recordings numbered above `after` that were sent with no place noted:
    /// their ids and keys, oldest first.
    pub(crate) fn unplaced(&self, after: u64, n: usize) -> io::Result<Vec<(u64, String)>> {
        use std::ops::Bound;
        let mut out = Vec::new();
        self.kv.read(|r| {
            let above = (Bound::Excluded(&after), Bound::Unbounded);
            r.scan(TRANSMISSIONS, above, false, |id, v| {
                if let Ok(t) = serde_json::from_slice::<Transmission>(&v)
                    && t.place.is_none()
                    && let Some(key) = t.object
                {
                    out.push((id, key));
                }
                Ok(out.len() < n)
            })
        })?;
        Ok(out)
    }

    /// The recordings `found` (their ids and keys) lie in `place`: noted in each entry that
    /// has none. How many were.
    pub(crate) fn note_place(
        &self,
        found: &[(u64, String)],
        place: &ClipPlace,
    ) -> io::Result<usize> {
        self.kv.write(|w| {
            let mut n = 0;
            for (id, key) in found {
                let entry = w
                    .get(TRANSMISSIONS, id)?
                    .and_then(|v| serde_json::from_slice::<Transmission>(&v).ok());
                let Some(mut t) =
                    entry.filter(|t| t.place.is_none() && t.object.as_ref() == Some(key))
                else {
                    continue;
                };
                t.place = Some(place.clone());
                let v = serde_json::to_vec(&t).map_err(db_err)?;
                w.insert(TRANSMISSIONS, id, v.as_slice())?;
                n += 1;
            }
            Ok(n)
        })
    }

    /// Transmission `id` needs no sending (gone, sent already, nothing to send): its mark
    /// taken off.
    pub fn clip_upload_done(&self, id: u64) -> io::Result<()> {
        self.kv.write(|w| w.remove(CLIP_UPLOADS, &id).map(|_| ()))
    }

    /// The object `at` is gone from its place (or given up on): its mark taken off.
    pub fn clip_delete_done(&self, at: &ClipAt) -> io::Result<()> {
        self.kv
            .write(|w| w.remove(CLIP_DELETES, at.mark_key().as_str()).map(|_| ()))
    }

    /// Whether the object `at` is still marked to be removed.
    pub(crate) fn clip_delete_owed(&self, at: &ClipAt) -> io::Result<bool> {
        let mark = self
            .kv
            .read(|r| r.get(CLIP_DELETES, at.mark_key().as_str()))?;
        Ok(mark.is_some())
    }

    /// The object `at`, to be removed with no place noted, was found in the place it says now:
    /// noted in its mark, before it is removed there. (With the program ended between the
    /// removal and its mark taken off, it was looked for at every start and found nowhere.)
    pub(crate) fn clip_delete_in(&self, at: &ClipAt) -> io::Result<()> {
        self.kv
            .write(|w| match w.remove(CLIP_DELETES, at.key.as_str())? {
                Some(_) => owe_removal(w, at),
                None => Ok(()),
            })
    }
}
