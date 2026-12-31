//! Saved stream destinations ("Go live" with ticked destinations): each a name and
//! the `stream_add` body that starts it, kept in the service's folder (readable by its own
//! account only: a stream key is a password). The state lists them without their keys.

use super::*;
use idn_common::text::url_parts;

/// The saved destinations' file.
pub(super) const DESTINATIONS_FILE: &str = "destinations.json";
/// At most this many.
const MAX_DESTINATIONS: usize = 32;

/// The saved list; one that can't be read is an error (never written over by the next save:
/// every destination and stream key lost).
fn load_checked(store: &store::Store) -> Result<Vec<Value>, String> {
    store
        .read::<Vec<Value>>(DESTINATIONS_FILE)
        .map(Option::unwrap_or_default)
}

/// The list saved in place of the one there, by the save under way: held across a change's
/// read and write (two saves at once took one id, the last write kept).
fn save(saving: &store::Saving<'_>, list: &[Value]) -> Result<(), String> {
    let data = serde_json::to_vec_pretty(list).map_err(|e| e.to_string())?;
    saving
        .write_bytes(DESTINATIONS_FILE, &data)
        .map_err(|e| format!("saving the destinations: {e}"))
}

/// A target shown without its secret: a stream's scheme and host (`rtmp://a.rtmp.youtube.com`),
/// a file as it is.
fn shown(target: &str) -> String {
    match url_parts(target) {
        Some(p) => format!("{}://{}", p.scheme, p.host),
        None => target.to_owned(),
    }
}

impl Service {
    /// The saved list, for reading only: none when it can't be read (logged).
    fn destinations(&self) -> Arc<Value> {
        self.store.shown(DESTINATIONS_FILE, |store| {
            Value::Array(load_checked(store).unwrap_or_default())
        })
    }

    /// The saved list, for a change of it.
    fn destinations_to_change(&self) -> Result<Vec<Value>, String> {
        // (One set aside as damaged is no longer what the state shows.)
        load_checked(&self.store).inspect_err(|_| self.store.forget(DESTINATIONS_FILE))
    }

    /// `destination_save {id?, name, body}` (body: as `stream_add` takes it): a new one or
    /// a change; answers its id.
    pub(super) fn destination_save(&self, v: &Value) -> Result<Value, String> {
        let name = v["name"].as_str().map(str::trim).unwrap_or("");
        if name.is_empty() || name.chars().count() > 60 {
            return Err("name: 1 to 60 characters".into());
        }
        let body = v["body"].clone();
        let target = body["url"].as_str().or(body["file"].as_str()).unwrap_or("");
        if !body.is_object() || target.trim().is_empty() {
            return Err("body: as stream_add takes it (with its url or file)".into());
        }
        // Checked as stream_add checks it: a key or a size it would refuse isn't saved for
        // later.
        known_fields("stream_add", &body, STREAM_ADD_FIELDS, STREAM_ADD_HINTS)
            .and_then(|()| one_target(&body))
            .and_then(|()| stream_size(&body))
            .map_err(|e| format!("body: {e}"))?;
        let saving = self.store.saving();
        let mut list = self.destinations_to_change()?;
        let id = match v["id"].as_str().filter(|i| !i.is_empty()) {
            Some(id) => {
                let d = list
                    .iter_mut()
                    .find(|d| d["id"] == id)
                    .ok_or(format!("no destination {id:?}"))?;
                d["name"] = json!(name);
                d["body"] = body;
                id.to_owned()
            }
            None => {
                if list.len() >= MAX_DESTINATIONS {
                    return Err(format!("at most {MAX_DESTINATIONS} destinations"));
                }
                // (Never one used before: a host that kept a removed one's id would start
                // another destination with it.)
                let id = loop {
                    let id = format!("d{}", idn_open_protocol::random::token_hex(6));
                    if !list.iter().any(|d| d["id"] == id) {
                        break id;
                    }
                };
                list.push(json!({"id": id, "name": name, "body": body}));
                id
            }
        };
        save(&saving, &list)?;
        self.show_version
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(json!({ "id": id }))
    }

    /// `destination_remove {id}`.
    pub(super) fn destination_remove(&self, v: &Value) -> Result<(), String> {
        let id = v["id"].as_str().unwrap_or("");
        let saving = self.store.saving();
        let mut list = self.destinations_to_change()?;
        let before = list.len();
        list.retain(|d| d["id"] != id);
        if list.len() == before {
            return Err(format!("no destination {id:?}"));
        }
        save(&saving, &list)?;
        self.show_version
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }

    /// `go_live {ids: [..]}`: each saved destination started as `stream_add` starts it;
    /// answers `{started: {id: stream id}, errors: {id: why}}`. One that runs already isn't
    /// started again (a platform given one key twice can refuse both streams). The streams
    /// first, then the recordings: a disk slow to answer holds up no stream.
    pub(super) fn go_live(&self, v: &Value) -> Result<Value, String> {
        let mut ids: Vec<&str> = v["ids"]
            .as_array()
            .ok_or("ids: the destinations to start")?
            .iter()
            .filter_map(Value::as_str)
            .collect();
        // Each once: a repeat started the same key or file again.
        let mut seen = std::collections::BTreeSet::new();
        ids.retain(|id| seen.insert(*id));
        let list = self.destinations();
        // (The file can't be read now: not that there is no such destination.)
        self.store.known(DESTINATIONS_FILE)?;
        let find = |id: &str| list.as_array()?.iter().find(|d| d["id"] == id);
        let (mut started, mut errors) = (serde_json::Map::new(), serde_json::Map::new());
        // (`false`, a stream, comes first; else as given.)
        ids.sort_by_key(|&id| {
            let target = find(id).and_then(|d| d["body"]["url"].as_str());
            target.is_none_or(str::is_empty)
        });
        for id in ids {
            let made = match find(id) {
                None => Err("no such destination".to_owned()),
                Some(d) => self.start_destination(id, d),
            };
            match made {
                Ok(stream) => started.insert(id.to_owned(), stream),
                Err(e) => errors.insert(id.to_owned(), json!(e)),
            };
        }
        Ok(json!({"started": started, "errors": errors}))
    }

    /// The saved destination `d`, `id`, started if it doesn't run: its stream's id.
    fn start_destination(&self, id: &str, d: &Value) -> Result<Value, String> {
        let mut body = d["body"].clone();
        if body["name"].is_null() {
            body["name"] = d["name"].clone();
        }
        let runs = || self.streams.is_running(id, body["url"].as_str());
        let already = || Err("already running".to_owned());
        if runs() {
            return already();
        }
        let file = self.streams.file_for(&self.sw, "stream_add", &body)?;
        let _starting = self.starting.lock_ok();
        // (Started meanwhile, by another ask or again after a crash.)
        if runs() {
            return already();
        }
        let r = self.streams.add(&self.sw, &body, file)?;
        if let Some(stream) = r["id"].as_u64() {
            let mut saved = self.streams.saved.lock_ok();
            saved.insert(stream, id.to_owned());
        }
        self.note_started("stream_add", &body, &r, Some(id));
        Ok(r["id"].clone())
    }

    /// The saved destination `id`'s `stream_add` body, its addresses whole. Never for the
    /// state.
    pub(super) fn destination_to_keep(&self, id: &str) -> Option<Value> {
        self.destinations()
            .as_array()?
            .iter()
            .find(|d| d["id"] == id)
            .map(|d| d["body"].clone())
    }

    /// The saved destinations for the state: id, name, kind, the target without its key.
    pub(super) fn destinations_state(&self) -> Value {
        json!(
            self.destinations()
                .as_array()
                .into_iter()
                .flatten()
                .map(|d| {
                    let b = &d["body"];
                    let target = b["url"]
                        .as_str()
                        .or(b["file"].as_str())
                        .unwrap_or("");
                    json!({
                        "id": d["id"],
                        "name": d["name"],
                        "kind": if super::rules::is_stream_target(target) { "stream" } else { "recording" },
                        "target": shown(target),
                        "codec": b["codec"],
                    })
                })
                .collect::<Vec<_>>()
        )
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_target_shown_without_its_key() {
        assert_eq!(
            super::shown("rtmp://a.rtmp.youtube.com/live2/abcd-efgh"),
            "rtmp://a.rtmp.youtube.com"
        );
        assert_eq!(
            super::shown("srt://user:pass@ingest.example:9000?streamid=secret"),
            "srt://ingest.example:9000"
        );
        assert_eq!(super::shown("Sunday.mp4"), "Sunday.mp4");
    }
}
