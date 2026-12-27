//! Recordings read back from where they were put, and the places never noted looked for.

use super::*;

/// An error when `file`, recording `id`'s object `at` as `from` gave it, is empty or shorter
/// than its entry says; said in the log once a recording. (A store that kept its size and
/// none of its content was answered as a sound of no bytes.)
async fn whole(sh: &Arc<Shared>, id: u64, at: &ClipAt, from: &str, file: &[u8]) -> io::Result<()> {
    let key = at.key.clone();
    // (The entry not read now: only an empty one is told.)
    let bytes = with_hub(sh, move |h| h.store.transmission(id))
        .await
        .and_then(Result::ok)
        .flatten()
        .filter(|t| t.object.as_ref() == Some(&key))
        .and_then(|t| t.object_bytes);
    if !file.is_empty() && bytes.is_none_or(|n| file.len() as u64 >= n) {
        sh.short.lock_ok().remove(&id);
        return Ok(());
    }
    let why = match bytes {
        Some(n) => format!("{from} gave {} of its sound's {n} bytes", file.len()),
        None => format!("{from} gave none of its sound"),
    };
    let first = {
        let mut said = sh.short.lock_ok();
        said.len() < SHORT_SAID && said.insert(id)
    };
    if first {
        sh.log(&format!("recording {id}: {why}"));
    }
    Err(io::Error::new(io::ErrorKind::InvalidData, why))
}

/// Recording `id`'s object `at`, read where it was put ([`Clips::fetch`]), an error when that
/// isn't all of it ([`whole`]); found in the store in use with no place noted, that place is
/// noted.
pub(super) async fn read(sh: Arc<Shared>, id: u64, at: ClipAt) -> io::Result<Vec<u8>> {
    let store = sh.store_of(&at)?;
    let from = at.place.as_ref().or(sh.place.as_ref());
    let from = from.map_or_else(|| "the site's bucket".to_owned(), ToString::to_string);
    let got = bounded(sh.settings.timeout, store.get(&at.key)).await;
    match got {
        Ok(Some(file)) => {
            whole(&sh, id, &at, &from, &file).await?;
            if at.place.is_none()
                && let Some(place) = sh.place.clone()
            {
                drop(tokio::task::spawn_blocking(move || {
                    if let Some(hub) = sh.hub() {
                        // (Not noted now: at the next read, or the next start.)
                        let _ = hub.store.note_place(&[(id, at.key)], &place);
                    }
                }));
            }
            Ok(file)
        }
        // (No place known to the host at all: one bucket, never another.)
        Ok(None) if at.place.is_none() && sh.place.is_some() => Err(not_open(&at)),
        Ok(None) => Err(Code::NotFound.io(format!("its sound is gone from {from}"))),
        Err(e) if not_found(&e) => Err(no_location(format!(
            "its sound was put in {from}, and that isn't in the list now ({e}): add it again \
             under the same id"
        ))),
        Err(e) => Err(io::Error::new(e.kind(), format!("{from}: {e}"))),
    }
}

/// Recordings with no place noted looked at in one go.
const UNPLACED_AT_ONCE: usize = 100;

/// Looks for the recordings with no place noted in the store in use (asked, not fetched),
/// and notes that place in the entries of those found there. Once a start, beside the
/// sending; waits while the store can't be reached. Nothing without such recordings.
pub(super) async fn note_places(sh: Arc<Shared>) {
    let (Some(store), Some(place)) = (sh.store.clone(), sh.place.clone()) else {
        return;
    };
    let at_once = sh.settings.uploads.max(1);
    let mut wait =
        idn_common::backoff::Backoff::new(sh.settings.retry_first, sh.settings.retry_max);
    let (mut after, mut noted, mut left) = (0u64, 0usize, 0usize);
    loop {
        // (The hub gone: the next start goes on.)
        let next = with_hub(&sh, move |h| h.store.unplaced(after, UNPLACED_AT_ONCE)).await;
        let mut rest = match next {
            Some(Ok(l)) => l,
            Some(Err(e)) => return sh.log(&format!("those with no place noted: {e}")),
            None => return,
        };
        let Some(last) = rest.last().map(|r| r.0) else {
            break;
        };
        let mut here: Vec<(u64, String)> = Vec::new();
        while !rest.is_empty() {
            let n = at_once.min(rest.len());
            let mut asked = tokio::task::JoinSet::new();
            for (id, key) in rest.drain(..n) {
                let (store, limit) = (store.clone(), sh.settings.timeout);
                asked.spawn(async move {
                    let r = bounded(limit, store.has(&key)).await;
                    (id, key, r)
                });
            }
            let mut away = false;
            while let Some(r) = asked.join_next().await {
                match r {
                    Ok((id, key, Ok(true))) => here.push((id, key)),
                    Ok((id, key, Err(e))) if !refused(&e) => {
                        rest.push((id, key));
                        away = true;
                    }
                    _ => left += 1,
                }
            }
            if away {
                if sh.hub().is_none() {
                    return;
                }
                tokio::time::sleep(wait.next()).await;
            } else {
                wait.reset();
            }
        }
        let at = place.clone();
        match with_hub(&sh, move |h| h.store.note_place(&here, &at)).await {
            Some(Ok(n)) => noted += n,
            Some(Err(e)) => return sh.log(&format!("their places not noted: {e}")),
            None => return,
        }
        after = last;
    }
    if noted + left > 0 {
        sh.log(&format!(
            "of those with no place noted, {noted} found in {place} and noted, {left} still \
             without one"
        ));
    }
}
