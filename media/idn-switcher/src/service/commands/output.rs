//! What leaves the switcher: this machine's screens, the program format, streams and their
//! saved destinations, going live, and recordings of single inputs.

use super::*;

impl Service {
    /// A screen of this machine (idn-display §D.3): {"screen": "1" | "kms:HDMI-A-1",
    /// "output": full name, or "" to turn it off, "audio": a sound card or null}.
    pub(super) fn cmd_screen(&self, c: &Call<'_>) -> Result<Value, String> {
        let (sw, v) = (c.sw, c.v);
        let screen = v["screen"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or("screen: its number or name")?;
        let mut list: Vec<_> = self
            .displays
            .screens()
            .into_iter()
            .filter(|s| s.screen != screen)
            .collect();
        if let Some(output) = v["output"].as_str().filter(|o| !o.is_empty()) {
            if !sw.outputs().iter().any(|o| o.1 == output) {
                return Err(format!("no output {output:?}"));
            }
            list.push(crate::displays::Screen {
                screen: screen.to_owned(),
                output: output.to_owned(),
                audio: v["audio"].as_str().map(str::to_owned),
            });
        }
        self.displays.set(list);
        self.save_screens();
        Ok(json!({}))
    }

    /// A stream added. (One to the address of one that runs is a second one, as asked; not
    /// when that one was started while this waited for it.)
    pub(super) fn cmd_stream_add(&self, c: &Call<'_>) -> Result<Value, String> {
        let runs = || self.streams.is_running("", c.v["url"].as_str());
        let before = runs();
        let file = self.streams.file_for(c.sw, "stream_add", c.v)?;
        let _starting = self.starting.lock_ok();
        if !before && runs() {
            return Err("already running".into());
        }
        let made = self.streams.add(c.sw, c.v, file)?;
        self.note_started("stream_add", c.v, &made, None);
        Ok(made)
    }

    /// The program format, from now (§S.38; not while live).
    pub(super) fn cmd_format(&self, c: &Call<'_>) -> Result<Value, String> {
        self.set_format(c.v)
    }

    /// Saved destinations (their keys kept here, never in the state).
    pub(super) fn cmd_destination_save(&self, c: &Call<'_>) -> Result<Value, String> {
        self.destination_save(c.v)
    }

    /// A saved destination removed.
    pub(super) fn cmd_destination_remove(&self, c: &Call<'_>) -> Result<Value, String> {
        done(self.destination_remove(c.v))
    }

    /// Going live.
    pub(super) fn cmd_go_live(&self, c: &Call<'_>) -> Result<Value, String> {
        self.go_live(c.v)
    }

    /// One input recorded on its own.
    pub(super) fn cmd_iso_add(&self, c: &Call<'_>) -> Result<Value, String> {
        // No file: the input's label as its name (in the recordings folder).
        let mut v = c.v.clone();
        if v["file"].as_str().is_none_or(|f| f.trim().is_empty()) {
            let input = v["input"].as_u64().ok_or("input: an input id")?;
            let label = self.label_of(u32::try_from(input).map_err(|_| "input: no such input")?);
            v["file"] = json!(rules::iso_file_name(&label));
        }
        // Its answer names the file written (" (2)" after a name taken, its folder).
        let file = self.streams.file_for(c.sw, "iso_add", &v)?;
        let _starting = self.starting.lock_ok();
        let made = self.streams.iso_add(c.sw, &v, file)?;
        self.note_started("iso_add", &v, &made, None);
        Ok(made)
    }

    /// Where recordings go.
    pub(super) fn cmd_recordings_place(&self, c: &Call<'_>) -> Result<Value, String> {
        self.cmd_recordings(c.v)
    }

    /// A recording paused or not: {"id", "paused"}.
    pub(super) fn cmd_stream_pause(&self, c: &Call<'_>) -> Result<Value, String> {
        let paused = match &c.v["paused"] {
            Value::Null => true,
            v => v.as_bool().ok_or("paused: true or false")?,
        };
        let (id, target) = self.stream_in(c)?;
        if rules::is_stream_target(&target) {
            return Err(format!("{id} is a stream: only a recording is paused"));
        }
        self.streams.pause(id, paused);
        self.save_running();
        Ok(json!({}))
    }

    /// A stream or recording removed: {"id"}.
    pub(super) fn cmd_stream_remove(&self, c: &Call<'_>) -> Result<Value, String> {
        let (id, _) = self.stream_in(c)?;
        self.streams.remove(id);
        self.note_removed(id);
        Ok(json!({}))
    }

    /// One that waits to be started again after a crash let go: {"waiting"}.
    pub(super) fn cmd_start_again_cancel(&self, c: &Call<'_>) -> Result<Value, String> {
        self.cancel_start_again(c.v)
    }

    /// What isn't brought back by itself after a crash (the state's `was_running`) is:
    /// {"on_air", "runs"}, each if given.
    pub(super) fn cmd_put_back(&self, c: &Call<'_>) -> Result<Value, String> {
        self.put_back(c.v)
    }

    /// It is let go: {"on_air", "runs"}, each if given.
    pub(super) fn cmd_put_back_cancel(&self, c: &Call<'_>) -> Result<Value, String> {
        self.put_back_cancel(c.v)
    }

    /// The stream or recording the body's `id` names, and its address or file. (One that
    /// isn't there was answered as done.)
    fn stream_in(&self, c: &Call<'_>) -> Result<(u64, String), String> {
        let id = c.v["id"].as_u64().ok_or("id: a number")?;
        let target = self.streams.target_of(id);
        Ok((id, target.ok_or_else(|| format!("no stream {id}"))?))
    }
}
