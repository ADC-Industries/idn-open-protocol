//! The titles' commands: their layers and fields, their data's rows, the templates kept,
//! and the timers they show.

use super::*;

impl Service {
    /// A title's layers, as a whole (§S.16).
    pub(super) fn cmd_title(&self, c: &Call<'_>) -> Result<Value, String> {
        let (sw, id) = (c.sw, c.id("id")?);
        // (Sent back as the state shows it: its data's address whole again.)
        let mut v = c.v.clone();
        whole_addresses(&mut v, &sw.title_to_keep(id));
        let set = || {
            let t = crate::title::Title::from_json(&v)?;
            // Its data source only from the allowed folders (§S.20).
            if let Some(d) = &t.data {
                sw.title_data_allowed(d)?;
            }
            sw.set_title(id, t)
        };
        set().map_err(|e| hide_in_text(&e, &v))?;
        self.save_sources();
        Ok(json!({}))
    }

    /// Some of a title's fields, live (§S.19): {"id", "fields": {"name": value}}.
    pub(super) fn cmd_title_fields(&self, c: &Call<'_>) -> Result<Value, String> {
        let f = crate::title::fields_from_json(&c.v["fields"])?;
        c.sw.set_title_fields(c.id("id")?, f)?;
        self.save_sources();
        Ok(json!({}))
    }

    /// A title's data moved on a row (§S.20): {"id", "action": next|previous|goto|
    /// play|pause, "n"}; "read" reads it again now.
    pub(super) fn cmd_title_row(&self, c: &Call<'_>) -> Result<Value, String> {
        let (sw, v) = (c.sw, c.v);
        let action = match v["action"].as_str().unwrap_or("") {
            "next" => SlideAction::Next,
            "previous" => SlideAction::Previous,
            "play" => SlideAction::Play,
            "pause" => SlideAction::Pause,
            "goto" => SlideAction::Goto(v["n"].as_u64().ok_or("n: a row, from 0")? as usize),
            "read" => return sw.title_data_read(c.id("id")?).map(|()| json!({})),
            _ => return Err("action: next, previous, goto, play, pause or read".into()),
        };
        done(sw.title_row(c.id("id")?, action))
    }

    /// A number added to a title's field (a score): {"id", "name", "by": 1}.
    pub(super) fn cmd_title_field_add(&self, c: &Call<'_>) -> Result<Value, String> {
        let v = c.v;
        let name = v["name"].as_str().ok_or("name: a field")?;
        let value =
            c.sw.add_title_field(c.id("id")?, name, v["by"].as_f64().unwrap_or(1.0))?;
        self.save_sources();
        Ok(json!({ "value": value }))
    }

    /// A title kept as a template: {"name", "title": {"layers", "fields"}}; with
    /// "title": null, removed.
    pub(super) fn cmd_title_template(&self, c: &Call<'_>) -> Result<Value, String> {
        let v = c.v;
        let name = v["name"]
            .as_str()
            .filter(|n| !n.is_empty() && n.len() <= 64)
            .ok_or("name: 1–64 characters")?;
        // (Held from the read to the write: of two templates saved at once, one was lost.)
        let _saving = self.saving.lock_ok();
        // (One that can't be read is set aside, not saved over.)
        let mut all: serde_json::Map<String, Value> =
            super::super::saved::load_saved_value(TEMPLATES_FILE)
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default();
        if v["title"].is_null() {
            all.remove(name);
        } else {
            let mut title = v["title"].clone();
            if let Some(was) = all.get(name) {
                whole_addresses(&mut title, was);
            }
            let t = crate::title::Title::from_json(&title)?;
            if all.len() >= 100 && !all.contains_key(name) {
                return Err("at most 100 templates".into());
            }
            all.insert(name.to_owned(), t.to_json());
        }
        Self::write_state_file(TEMPLATES_FILE, &Value::Object(all))?;
        Ok(json!({}))
    }

    /// A timer (§S.19): {"name", "action": set|start|stop|reset|remove, "mode":
    /// down|up|until, "seconds", "until": "HH:MM"}.
    pub(super) fn cmd_timer(&self, c: &Call<'_>) -> Result<Value, String> {
        let v = c.v;
        let name = v["name"].as_str().unwrap_or("");
        let action = match v["action"].as_str().unwrap_or("") {
            "set" => TimerAction::Set(timer_mode(v)?),
            "start" => TimerAction::Start,
            "stop" => TimerAction::Stop,
            "reset" => TimerAction::Reset,
            "remove" => TimerAction::Remove,
            _ => return Err("action: set, start, stop, reset or remove".into()),
        };
        c.sw.timer(name, action)?;
        if matches!(action, TimerAction::Set(_) | TimerAction::Remove) {
            self.save_timers();
        }
        Ok(json!({}))
    }
}
