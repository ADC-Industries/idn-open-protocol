//! The one command that answers an address with its secrets: a stream key someone must
//! type into an encoder, a camera's password. An administrator's
//! ([`ADMIN_COMMANDS`](crate::show::ADMIN_COMMANDS)), so no cue may run it either.

use super::*;
use crate::address::whole_address;

/// The places an address can be asked of: one of them a call.
const PLACES: [&str; 5] = ["input", "destination", "stream", "cue", "template"];

impl Service {
    /// An address the state shows masked, whole: {"input": id or label | "destination": id
    /// | "stream": id | "cue": n | "template": name, "at": where in it, when it has
    /// several}. (Its errors quote nothing they were given: they reach the audit.)
    pub(super) fn cmd_address_whole(&self, c: &Call<'_>) -> Result<Value, String> {
        let v = c.v;
        let given: Vec<&str> = PLACES.into_iter().filter(|k| !v[*k].is_null()).collect();
        let [place] = given[..] else {
            return Err("give one of input, destination, stream, cue or template".into());
        };
        let at = match &v["at"] {
            Value::Null => None,
            Value::String(at) => Some(at.as_str()),
            _ => return Err("at: a text, as /source/title/data/from".into()),
        };
        let kept = match place {
            "input" => self.input_to_keep(&v[place]),
            "destination" => v[place]
                .as_str()
                .and_then(|id| self.destination_to_keep(id)),
            "stream" => v[place]
                .as_u64()
                .and_then(|id| self.streams.urls.lock_ok().get(&id).cloned())
                .map(|url| json!({ "url": url })),
            "cue" => v[place]
                .as_u64()
                .and_then(|n| usize::try_from(n).ok()?.checked_sub(1))
                .and_then(|k| Some(self.show.lock_ok().show.cues.get(k)?.to_json())),
            _ => v[place]
                .as_str()
                .and_then(|name| self.saved_templates().remove(name)),
        }
        .ok_or_else(|| format!("{place}: none such with an address"))?;
        let address = whole_address(&kept, at)?;
        // (That it was given, never the address; who asked is in the audit.)
        idn_open_protocol::log::log(&format!(
            "switcher: an address given whole (address_whole, {place})"
        ));
        Ok(json!({ "address": address }))
    }

    /// The input `which` (its id or label) with its addresses whole, laid out as the state
    /// shows it: its `source` and `filters`, and what plays into it as `media`.
    fn input_to_keep(&self, which: &Value) -> Option<Value> {
        let id = match which {
            Value::String(label) => self.sw.input_by_label(label)?,
            n => u32::try_from(n.as_u64()?).ok()?,
        };
        let st = self.sw.state_to_keep();
        let i = st["inputs"].as_array()?.iter().find(|i| i["id"] == id)?;
        Some(json!({
            "source": i["source"],
            "filters": i["filters"],
            "media": self.media.to_keep(id),
        }))
    }
}
