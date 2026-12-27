//! One recording sent: made into its clip, put in the bucket, asked for again, noted.

use super::*;
use crate::store::PutTo;

/// A recording made ready to send, or what became of it.
enum Prepared {
    /// Its key and its Ogg Opus file.
    Send(String, Vec<u8>),
    Done(Done),
}

/// Recording `id` made into its clip and key (on a thread that may wait: the store, the
/// file).
fn prepare(sh: &Shared, id: u64) -> Prepared {
    // (The hub gone: Voice is stopping; its mark stays for the next start.)
    let Some(hub) = sh.hub() else {
        return Prepared::Done(Done::Nothing(id));
    };
    let t = match hub.store.transmission(id) {
        Ok(Some(t)) => t,
        // Removed meanwhile, with its file.
        Ok(None) => {
            let _ = hub.store.clip_upload_done(id);
            // (What an earlier try may have put is marked to be removed since then.)
            sh.missed.store(true, Ordering::Relaxed);
            return Prepared::Done(Done::Nothing(id));
        }
        Err(e) => return Prepared::Done(Done::Later(id, format!("the store: {e}"))),
    };
    if t.object.is_some() {
        // Sent before; its file left by a stop between the two.
        crate::record::remove(&sh.dir, id);
        let _ = hub.store.clip_upload_done(id);
        return Prepared::Done(Done::Nothing(id));
    }
    let frames = match crate::record::read(&sh.dir, id) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound && crate::record::is_gone(&sh.dir, id) => {
            sh.log(&format!("recording {id}: no file to send"));
            let _ = hub.store.clip_upload_done(id);
            return Prepared::Done(Done::Nothing(id));
        }
        Err(e) => return Prepared::Done(Done::Unread(id, format!("its file: {e}"))),
    };
    // Stereo when its first packet is (an IEM channel's), else mono: as `/sound` makes it.
    let stereo = frames
        .first()
        .is_some_and(|(_, p)| crate::ogg::packet_stereo(p));
    let (body, n) = crate::ogg::encode(
        id as u32,
        if stereo { 2 } else { 1 },
        frames.iter().map(|(_, p)| p.as_slice()),
    );
    if n == 0 {
        return Prepared::Done(Done::Held(id, "no Opus packet in it".into()));
    }
    let channel = t.channel.map(|c| {
        hub.store
            .channels()
            .ok()
            .and_then(|l| l.into_iter().find(|x| x.id == c))
            .map_or_else(|| format!("channel-{c}"), |x| x.name)
    });
    let key = object_key(
        &sh.settings.prefix,
        &sh.settings.site,
        &t,
        channel.as_deref(),
    );
    Prepared::Send(key, body)
}

/// The last bytes of a recording's object read back once it was sent: its last sound.
const TAIL: usize = 4096;

/// Sends recording `id`: its entry marked with its object once the bucket confirmed it, says
/// it holds all of it and gives its last bytes back, and only then its file removed. (An
/// address that answers yes to everything, a proxy or a web page, took each recording and
/// kept none; so did a store that remembered only the sizes.)
pub(super) async fn upload(sh: Arc<Shared>, id: u64) -> Done {
    let Some(store) = sh.store.clone() else {
        return Done::Nothing(id);
    };
    let made = {
        let sh = sh.clone();
        tokio::task::spawn_blocking(move || prepare(&sh, id)).await
    };
    let (key, body) = match made {
        Ok(Prepared::Send(key, body)) => (key, body),
        Ok(Prepared::Done(d)) => return d,
        Err(e) => return Done::Held(id, format!("making its clip: {e}")),
    };
    let bytes = body.len() as u64;
    let tail = body[body.len().saturating_sub(TAIL)..].to_vec();
    let place = sh.place.clone();
    let at = ClipAt { key, place };
    let to = at.clone();
    match with_hub(&sh, move |h| h.store.clip_upload_to(id, &to)).await {
        Some(Ok(PutTo::Go)) => {}
        Some(Ok(PutTo::Moved)) => sh.missed.store(true, Ordering::Relaxed),
        Some(Ok(PutTo::Wait)) => {
            return Done::Later(id, "an earlier one at its place is removed first".into());
        }
        Some(Err(e)) => return Done::Later(id, format!("the store: {e}")),
        // (Voice is stopping: its mark stays for the next start.)
        None => return Done::Nothing(id),
    }
    if let Err(e) = bounded(sh.settings.timeout, store.put(&at.key, body, CONTENT_TYPE)).await {
        return Done::Later(id, e.to_string());
    }
    // (What isn't right there is sent again to the same key; its mark stays till then.)
    match bounded(sh.settings.timeout, store.size(&at.key)).await {
        Ok(ClipSize::Bytes(n)) if n == bytes => {}
        Ok(ClipSize::Unknown) => {}
        Ok(there) => {
            let holds = match there {
                ClipSize::Bytes(n) => format!("{n} of its {bytes} bytes"),
                _ => "nothing".into(),
            };
            let why = format!("the bucket said it took it and holds {holds}");
            return Done::Later(id, why);
        }
        Err(e) => return Done::Later(id, format!("asking what the bucket holds: {e}")),
    }
    let (from, len) = (bytes - tail.len() as u64, tail.len() as u64);
    match bounded(sh.settings.timeout, store.piece(&at.key, from, len)).await {
        Ok(Some(there)) if there != tail => {
            let why = "the bucket said it took it and gives back other bytes than were sent";
            return Done::Later(id, why.into());
        }
        Ok(_) => {}
        Err(e) => return Done::Later(id, format!("reading back what the bucket holds: {e}")),
    }
    let confirmed = {
        let sh = sh.clone();
        tokio::task::spawn_blocking(move || {
            let Some(hub) = sh.hub() else {
                // (Marked still: sent again, to the same key, at the next start.)
                return Done::Nothing(id);
            };
            match hub.store.set_object(id, &at, bytes) {
                Ok(true) => {
                    crate::record::remove(&sh.dir, id);
                    Done::Uploaded(id)
                }
                Ok(false) => Done::UploadedGone(id, at),
                Err(e) => Done::Later(id, format!("the store: {e}")),
            }
        })
        .await
    };
    confirmed.unwrap_or_else(|e| Done::Later(id, e.to_string()))
}
