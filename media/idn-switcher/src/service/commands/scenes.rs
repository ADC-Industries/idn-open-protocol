//! The scenes' commands: their layers and the layers' sound, global layers, a scene's desk
//! snapshot, and the multiview.

use super::*;

impl Service {
    /// A scene layer's sound (§S.12): the layer by `layer` (its id) or `item` (its
    /// place, from 0).
    pub(super) fn cmd_scene_item_sound(&self, c: &Call<'_>) -> Result<Value, String> {
        let v = c.v;
        let layer = match (v["layer"].as_u64(), v["item"].as_u64()) {
            (Some(l), _) => {
                crate::scene::LayerRef::Id(u32::try_from(l).map_err(|_| "layer: no such layer")?)
            }
            (None, Some(i)) => crate::scene::LayerRef::Index(i as usize),
            _ => return Err("layer: the layer's id (or item: its place, from 0)".into()),
        };
        let volume = v["volume_db"].as_f64().map(|x| x as f32);
        c.sw.scene_item_sound(c.id("id")?, layer, volume, v["muted"].as_bool())?;
        self.save_scenes();
        Ok(json!({}))
    }

    /// A scene's layers, as a whole (§S.12).
    pub(super) fn cmd_scene_items(&self, c: &Call<'_>) -> Result<Value, String> {
        let items = crate::scene::items_from_json(&c.v["items"])?;
        c.sw.scene_items(c.id("id")?, items)?;
        self.save_scenes();
        Ok(json!({}))
    }

    /// One layer of a scene shown or hidden, with its fade (§S.12): live, not undone.
    pub(super) fn cmd_scene_layer_visible(&self, c: &Call<'_>) -> Result<Value, String> {
        let (sw, v) = (c.sw, c.v);
        let layer = v["layer"]
            .as_u64()
            .and_then(|l| u32::try_from(l).ok())
            .ok_or("layer: the layer's id")?;
        let on = v["on"].as_bool().unwrap_or(true);
        match v.get("fade").filter(|f| !f.is_null()) {
            // This once over `fade` seconds (0: a cut), not the layer's own.
            Some(f) => sw.scene_layer_visible_fade(
                c.id("scene")?,
                layer,
                on,
                f.as_f64().ok_or("fade: seconds")? as f32,
            )?,
            None => sw.scene_layer_visible(c.id("scene")?, layer, on)?,
        }
        self.save_scenes();
        Ok(json!({}))
    }

    /// A global layer defined or changed (§S.5): {"layer": {...}, "add_to_scenes"}.
    pub(super) fn cmd_global_layer(&self, c: &Call<'_>) -> Result<Value, String> {
        let v = c.v;
        let def = crate::scene::Item::from_json(&v["layer"])?;
        self.unplaced_globals.lock_ok().remove(&u64::from(def.id));
        let gid =
            c.sw.set_global_layer(def, v["add_to_scenes"].as_bool().unwrap_or(false))?;
        self.save_globals();
        self.save_scenes();
        Ok(json!({"id": gid}))
    }

    /// A global layer removed: {"id"}.
    pub(super) fn cmd_global_layer_remove(&self, c: &Call<'_>) -> Result<Value, String> {
        let gid = c.v["id"]
            .as_u64()
            .and_then(|g| u32::try_from(g).ok())
            .ok_or("id: a global layer's")?;
        c.sw.remove_global_layer(gid)?;
        self.save_globals();
        self.save_scenes();
        Ok(json!({}))
    }

    /// A scene's desk snapshot recalled as it goes live: {id, desk, snapshot}
    /// (snapshot "" or null: none).
    pub(super) fn cmd_scene_snapshot(&self, c: &Call<'_>) -> Result<Value, String> {
        let v = c.v;
        let to = match (v["desk"].as_str(), v["snapshot"].as_str()) {
            (Some(d), Some(s)) if !d.trim().is_empty() && !s.trim().is_empty() => {
                Some((d.trim().to_owned(), s.trim().to_owned()))
            }
            _ => None,
        };
        let id = c.id("id")?;
        self.set_kept("on_air_snapshot", id, || c.sw.scene_snapshot(id, to))
    }

    /// The multiview's layout (§S.7): its tiles, or null for the default.
    pub(super) fn cmd_multiview_layout(&self, c: &Call<'_>) -> Result<Value, String> {
        let tiles = match &c.v["tiles"] {
            Value::Null => None,
            t => Some(crate::multiview::layout_from_json(t)?),
        };
        c.sw.set_multiview_layout(tiles)?;
        self.save_multiview();
        Ok(json!({}))
    }

    /// The program announced on the network or not (§S.2).
    pub(super) fn cmd_publish_program(&self, c: &Call<'_>) -> Result<Value, String> {
        let on = c.v["on"].as_bool().ok_or("on: true or false")?;
        c.sw.publish_program(on)?;
        Ok(json!({}))
    }

    /// What the frame clock follows and the frame synchroniser: {"follow":
    /// "auto"|"own", "frame_sync": true|false}, one at least; kept for the next start.
    pub(super) fn cmd_clock(&self, c: &Call<'_>) -> Result<Value, String> {
        let own = match (c.v["follow"].as_str(), c.v["follow"].is_null()) {
            (Some("auto"), _) => Some(false),
            (Some("own"), _) => Some(true),
            (None, true) => None,
            _ => return Err("follow: auto or own".into()),
        };
        let sync = match &c.v["frame_sync"] {
            Value::Null => None,
            Value::Bool(b) => Some(*b),
            _ => return Err("frame_sync: true or false".into()),
        };
        if own.is_none() && sync.is_none() {
            return Err("follow: auto or own; frame_sync: true or false".into());
        }
        if let Some(own) = own {
            c.sw.set_frame_clock(own)?;
        }
        if let Some(on) = sync {
            c.sw.set_frame_sync(on)?;
        }
        self.save_clock();
        Ok(json!({}))
    }

    /// The memory delayed pictures may take, MiB, and who pays where it isn't enough: {"whole",
    /// "held_mb", "delay_mb", "gpu_mb", "gpu_total_mb"}, one at least, a figure of 0 as the
    /// switcher was started; kept for the next start.
    pub(super) fn cmd_delay_memory(&self, c: &Call<'_>) -> Result<Value, String> {
        let mb = |k: &str| match &c.v[k] {
            Value::Null => Ok(None),
            v => (v.as_u64().and_then(|n| u32::try_from(n).ok()).map(Some))
                .ok_or_else(|| format!("{k}: a whole number of MiB")),
        };
        let change = crate::DelayMemory {
            whole: c.v["whole"].as_bool(),
            held_mb: mb("held_mb")?,
            delay_mb: mb("delay_mb")?,
            gpu_mb: mb("gpu_mb")?,
            gpu_total_mb: mb("gpu_total_mb")?,
        };
        if change == Default::default() {
            return Err(
                "whole: true or false; held_mb, delay_mb, gpu_mb, gpu_total_mb: MiB".into(),
            );
        }
        c.sw.set_delay_memory(change)?;
        self.save_delay_memory();
        Ok(json!({}))
    }

    /// Whether sources the site's list doesn't have are looked for on the local network:
    /// {"on": true|false}, or null for what the switcher was started with; kept for the next
    /// start.
    pub(super) fn cmd_mdns_fallback(&self, c: &Call<'_>) -> Result<Value, String> {
        let on = match c.v.get("on") {
            Some(Value::Null) => None,
            Some(Value::Bool(on)) => Some(*on),
            _ => return Err("on: true, false or null".into()),
        };
        c.sw.mdns_fallback(on)?;
        self.save_network();
        Ok(json!({}))
    }

    /// The compositor's chroma (§S.2a): {"setting": "auto"|"422"|"420", "graphics_422",
    /// "hold_s"}, each optional; kept for the next start.
    pub(super) fn cmd_compositor_chroma(&self, c: &Call<'_>) -> Result<Value, String> {
        let v = c.v;
        let setting = match &v["setting"] {
            Value::Null => None,
            Value::String(s) => Some(crate::chroma::ChromaSetting::parse(s)?),
            _ => return Err("setting: auto, 422 or 420".into()),
        };
        c.sw.set_compositor_chroma(
            setting,
            v["graphics_422"].as_bool(),
            v["hold_s"].as_f64().map(|h| h as f32),
        )?;
        self.save_chroma();
        Ok(json!({}))
    }

    /// How the compositor mixes the program (§S.9): {"setting": "auto"|"linear"|"coded",
    /// "knee", "peak_nits"}, each optional; kept for the next start.
    pub(super) fn cmd_compositor_mixing(&self, c: &Call<'_>) -> Result<Value, String> {
        let v = c.v;
        let setting = match &v["setting"] {
            Value::Null => None,
            Value::String(s) => Some(crate::mixing::MixingSetting::parse(s)?),
            _ => return Err("setting: auto, linear or coded".into()),
        };
        c.sw.set_compositor_mixing(
            setting,
            v["knee"].as_f64().map(|k| k as f32),
            v["peak_nits"].as_f64().map(|n| n as f32),
        )?;
        self.save_mixing();
        Ok(json!({}))
    }

    /// The multiview sent on the network or not (§S.7).
    pub(super) fn cmd_multiview(&self, c: &Call<'_>) -> Result<Value, String> {
        let on = c.v["output"].as_bool().ok_or("output: true or false")?;
        c.sw.multiview_output(on)?;
        self.save_multiview();
        Ok(json!({}))
    }
}
