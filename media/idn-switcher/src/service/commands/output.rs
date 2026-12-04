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

    /// A stream added.
    pub(super) fn cmd_stream_add(&self, c: &Call<'_>) -> Result<Value, String> {
        self.streams.add(c.sw, c.v)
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
        // No file: the input's label as its name (in Videos/IDN Recordings).
        let mut v = c.v.clone();
        if v["file"].as_str().is_none_or(|f| f.trim().is_empty()) {
            let input = v["input"].as_u64().ok_or("input: an input id")?;
            let label = self.label_of(u32::try_from(input).map_err(|_| "input: no such input")?);
            v["file"] = json!(rules::iso_file_name(&label));
        }
        // Its answer names the file written (" (2)" after a name taken, its folder).
        self.streams.iso_add(c.sw, &v)
    }

    /// A stream paused or not: {"id", "paused"}.
    pub(super) fn cmd_stream_pause(&self, c: &Call<'_>) -> Result<Value, String> {
        let v = c.v;
        self.streams.pause(
            v["id"].as_u64().ok_or("id: a number")?,
            v["paused"].as_bool().unwrap_or(true),
        );
        Ok(json!({}))
    }

    /// A stream removed: {"id"}.
    pub(super) fn cmd_stream_remove(&self, c: &Call<'_>) -> Result<Value, String> {
        self.streams
            .remove(c.v["id"].as_u64().ok_or("id: a number")?);
        Ok(json!({}))
    }
}
