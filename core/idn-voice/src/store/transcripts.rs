//! Transcripts of recordings (§V.7): kept with their recording, one a language, and searched.

use super::*;

/// A transcript's key: its recording's id, then its language.
fn transcript_key(id: u64, language: &str) -> Vec<u8> {
    let mut k = id.to_be_bytes().to_vec();
    k.extend_from_slice(language.as_bytes());
    k
}

/// The keys of every transcript of recording `id`: from its id to the next one's.
pub(super) fn transcripts_of_key(id: u64) -> ([u8; 8], [u8; 8]) {
    (id.to_be_bytes(), id.saturating_add(1).to_be_bytes())
}

impl Store {
    // ---- transcripts (§V.7)

    /// Keeps `t` as recording `id`'s transcript in its language (replacing one there was),
    /// its language listed in the recording's entry, in one write. `false` when the
    /// recording is gone (removed while its transcript was made): nothing is kept then.
    pub fn put_transcript(&self, id: u64, t: &Transcript) -> io::Result<bool> {
        self.flush()?;
        let v = serde_json::to_vec(t).map_err(db_err)?;
        self.kv.write(|w| {
            let Some(mut x) = w
                .get(TRANSMISSIONS, &id)?
                .and_then(|v| serde_json::from_slice::<Transmission>(&v).ok())
            else {
                return Ok(false);
            };
            w.insert(
                TRANSCRIPTS,
                transcript_key(id, &t.language).as_slice(),
                v.as_slice(),
            )?;
            if !x.transcripts.contains(&t.language) {
                x.transcripts.push(t.language.clone());
                x.transcripts.sort();
                let e = serde_json::to_vec(&x).map_err(db_err)?;
                w.insert(TRANSMISSIONS, &id, e.as_slice())?;
            }
            Ok(true)
        })
    }

    /// Recording `id`'s transcript in `language`, if one is kept.
    pub fn transcript(&self, id: u64, language: &str) -> io::Result<Option<Transcript>> {
        Ok(self
            .kv
            .read(|r| r.get(TRANSCRIPTS, transcript_key(id, language).as_slice()))?
            .and_then(|v| serde_json::from_slice(&v).ok()))
    }

    /// Every transcript kept of recording `id`, by language.
    pub fn transcripts_of(&self, id: u64) -> io::Result<Vec<Transcript>> {
        let (lo, hi) = transcripts_of_key(id);
        let rows = self
            .kv
            .read(|r| r.range(TRANSCRIPTS, lo.as_slice()..hi.as_slice(), usize::MAX))?;
        Ok(rows
            .into_iter()
            .filter_map(|(_, v)| serde_json::from_slice(&v).ok())
            .collect())
    }

    /// Forgets recording `id`'s transcript in `language`, or (none) all of them, and takes
    /// them off its entry, in one write: the languages forgotten, or none when there is no
    /// such recording.
    pub fn remove_transcripts(
        &self,
        id: u64,
        language: Option<&str>,
    ) -> io::Result<Option<Vec<String>>> {
        self.flush()?;
        self.kv.write(|w| {
            let Some(mut x) = w
                .get(TRANSMISSIONS, &id)?
                .and_then(|v| serde_json::from_slice::<Transmission>(&v).ok())
            else {
                return Ok(None);
            };
            let (lo, hi) = transcripts_of_key(id);
            let mut gone = Vec::new();
            for (k, _) in w.range(TRANSCRIPTS, lo.as_slice()..hi.as_slice(), usize::MAX)? {
                let lang = String::from_utf8_lossy(k.get(8..).unwrap_or_default()).into_owned();
                if language.is_none_or(|l| l == lang) {
                    w.remove(TRANSCRIPTS, k.as_slice())?;
                    gone.push(lang);
                }
            }
            let before = x.transcripts.len();
            x.transcripts
                .retain(|l| language.is_some_and(|one| one != l));
            if x.transcripts.len() != before {
                let e = serde_json::to_vec(&x).map_err(db_err)?;
                w.insert(TRANSMISSIONS, &id, e.as_slice())?;
            }
            Ok(Some(gone))
        })
    }

    /// The transmissions `pick` names that match `keep` and have a transcript `found` takes,
    /// each with those transcripts: at most [`Pick::limit`] transmissions, newest first in
    /// the scan, in the order `pick` asks. One read: the transcripts are read only for the
    /// transmissions that have any.
    pub fn search_transcripts(
        &self,
        pick: &Pick,
        keep: impl Fn(&Transmission) -> bool,
        found: impl Fn(&Transcript) -> bool,
    ) -> io::Result<Vec<(Transmission, Vec<Transcript>)>> {
        use std::ops::Bound;
        let _ = self.flush();
        let mut out = Vec::new();
        if pick.limit == 0 {
            return Ok(out);
        }
        let below = pick
            .before_id
            .as_ref()
            .map_or(Bound::Unbounded, Bound::Excluded);
        self.kv.read(|r| {
            r.scan(TRANSMISSIONS, (Bound::Unbounded, below), true, |_, v| {
                let Ok(x) = serde_json::from_slice::<Transmission>(&v) else {
                    return Ok(true);
                };
                if x.start_ms < pick.since_ms {
                    return Ok(false);
                }
                if x.transcripts.is_empty()
                    || pick.until_ms.is_some_and(|u| x.start_ms >= u)
                    || !keep(&x)
                {
                    return Ok(true);
                }
                let (lo, hi) = transcripts_of_key(x.id);
                let hits: Vec<Transcript> = r
                    .range(TRANSCRIPTS, lo.as_slice()..hi.as_slice(), usize::MAX)?
                    .into_iter()
                    .filter_map(|(_, t)| serde_json::from_slice::<Transcript>(&t).ok())
                    .filter(|t| found(t))
                    .collect();
                if !hits.is_empty() {
                    out.push((x, hits));
                }
                Ok(out.len() < pick.limit)
            })
        })?;
        if !pick.newest_first {
            out.reverse();
        }
        Ok(out)
    }
}
