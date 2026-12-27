//! One object removed from where it was put, and its mark taken off.

use super::*;

/// `at` as its mark has it once it was found in the store in use with no place noted.
fn found_here(sh: &Shared, at: &ClipAt) -> Option<ClipAt> {
    let place = sh.place.clone().filter(|_| at.place.is_none())?;
    Some(ClipAt {
        key: at.key.clone(),
        place: Some(place),
    })
}

/// The mark of the removal `at` taken off, with its place noted since or not.
pub(super) async fn unmark(sh: Arc<Shared>, at: ClipAt) {
    let marks = [found_here(&sh, &at), Some(at)];
    let done = with_hub(&sh, move |h| {
        marks
            .iter()
            .flatten()
            .try_for_each(|m| h.store.clip_delete_done(m))
    });
    if let Some(Err(e)) = done.await {
        // (Removed again later, which does no harm.)
        sh.log(&format!("a removal's mark not taken off: {e}"));
    }
}

/// Removes the object `at` where it was put; its mark taken off once that place confirmed
/// it. With no place noted it must be in the store in use: a removal says the same of one
/// that isn't there, and its sound would stay where it is. A store that refuses to say (an
/// S3 one does for a missing object when the key may not list) hasn't refused the removal,
/// which stays owed. (It counted as a try, and after the last the removal was given up.)
pub(super) async fn delete(sh: Arc<Shared>, at: ClipAt) -> Done {
    let limit = sh.settings.timeout;
    let store = match sh.store_of(&at) {
        Ok(s) => s,
        Err(e) if at.place.is_none() => return Done::DeleteElsewhere(at, e.to_string()),
        Err(e) => return Done::DeleteLater(at, e),
    };
    let here = found_here(&sh, &at);
    // Whether it is still marked, and whether as found here before. (One done meanwhile isn't
    // removed twice: a recording may have been put there since.)
    let marks = (at.clone(), here.clone());
    let marked = with_hub(&sh, move |h| {
        let noted = match &marks.1 {
            Some(m) => h.store.clip_delete_owed(m)?,
            None => false,
        };
        io::Result::Ok((noted, noted || h.store.clip_delete_owed(&marks.0)?))
    });
    let noted = match marked.await {
        Some(Ok((noted, true))) => noted,
        Some(Ok((_, false))) => return Done::Deleted(at),
        Some(Err(e)) => return Done::DeleteLater(at, not_marked(&e)),
        None => return Done::DeleteLater(at, io::Error::other("Voice is stopping")),
    };
    if let Some(here) = here.filter(|_| !noted) {
        match bounded(limit, store.has(&at.key)).await {
            Ok(true) => {}
            Ok(false) => {
                let why = not_open(&at).to_string();
                return Done::DeleteElsewhere(at, why);
            }
            Err(e) if refused(&e) => {
                let why = format!(
                    "where it was put was never noted, and the store in use refuses to say \
                     whether it is there ({e})"
                );
                return Done::DeleteElsewhere(at, why);
            }
            Err(e) => return Done::DeleteLater(at, e),
        }
        if let Some(Err(e)) = with_hub(&sh, move |h| h.store.clip_delete_in(&here)).await {
            return Done::DeleteLater(at, not_marked(&e));
        }
    }
    if let Err(e) = bounded(limit, store.delete(&at.key)).await {
        return Done::DeleteLater(at, e);
    }
    unmark(sh, at.clone()).await;
    Done::Deleted(at)
}

/// The store's own failure `e` over a removal's mark: no refusal of the bucket's, whatever
/// its kind.
fn not_marked(e: &io::Error) -> io::Error {
    io::Error::other(format!("the store: {e}"))
}
