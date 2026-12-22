//! The program's commands and the independent mixes': what is on preview and program,
//! takes and transitions, fade to black, closed captions.

use super::*;
use crate::service::kept_program::Part;

impl Service {
    /// An input to preview.
    pub(super) fn cmd_preview(&self, c: &Call<'_>) -> Result<Value, String> {
        done(c.sw.preview(c.id("id")?))
    }

    /// An input to program, at once.
    pub(super) fn cmd_program(&self, c: &Call<'_>) -> Result<Value, String> {
        done(c.sw.program(c.id("id")?))
    }

    /// A cut: preview to program at once.
    pub(super) fn cmd_cut(&self, c: &Call<'_>) -> Result<Value, String> {
        done(c.sw.cut())
    }

    /// Preview to program with the transition.
    pub(super) fn cmd_auto(&self, c: &Call<'_>) -> Result<Value, String> {
        done(c.sw.auto())
    }

    /// The T-bar moved: {"position"}.
    pub(super) fn cmd_tbar(&self, c: &Call<'_>) -> Result<Value, String> {
        done(c.sw.tbar(c.f("position", 0.0)))
    }

    /// The transition: {"kind", "duration", "soft"; a luma's "pattern", "invert"}.
    pub(super) fn cmd_transition(&self, c: &Call<'_>) -> Result<Value, String> {
        let v = c.v;
        let name = v["kind"].as_str().unwrap_or("mix");
        let kind = if name == "luma" {
            Kind::Luma {
                pattern: c.id("pattern")?,
                soft: c.f("soft", 0.05).clamp(0.0, 1.0),
                invert: v["invert"].as_bool().unwrap_or(false),
            }
        } else {
            Kind::parse(name, c.f("soft", 0.05)).ok_or(
                "kind: cut, mix, fade, wipe-left|right|up|down|circle, zoom, luma, stinger-1…8",
            )?
        };
        done(self.set_program_part(Part::Transition, || {
            c.sw.transition(kind, c.f("duration", 1.0))
        }))
    }

    /// A stinger slot (§S.14): {"n": 1–8, "input": id or label, "duration": s, "cut": s},
    /// or {"n": …, "input": null} to empty it.
    pub(super) fn cmd_stinger(&self, c: &Call<'_>) -> Result<Value, String> {
        let v = c.v;
        let n = v["n"].as_u64().ok_or("n: 1 to 8")? as usize;
        // By id or label, as the other commands take an input (a cue's label comes as the
        // `id`); one that names no input is an error, not an emptied slot.
        let input = match &v["input"] {
            Value::Null if v["id"].is_null() => None,
            Value::Number(_) => Some(c.id("input")?),
            Value::Null | Value::String(_) => Some(c.id("id")?),
            _ => return Err("input: an input's id or label, or null to empty the slot".into()),
        };
        let slot = input.map(|input| crate::Stinger {
            input,
            duration: c.f("duration", 1.0),
            cut: c.f("cut", 0.5),
        });
        done(self.set_program_part(Part::Stinger(n), || c.sw.stinger(n, slot)))
    }

    /// Fade to black.
    pub(super) fn cmd_ftb(&self, c: &Call<'_>) -> Result<Value, String> {
        done(c.sw.ftb())
    }

    /// Closed captions on the program (§S.29): a line.
    pub(super) fn cmd_caption(&self, c: &Call<'_>) -> Result<Value, String> {
        done(c.sw.caption(c.v["text"].as_str().unwrap_or("")))
    }

    /// Closed captions on the program (§S.29): on/off and when they clear.
    pub(super) fn cmd_captions(&self, c: &Call<'_>) -> Result<Value, String> {
        let (sw, v) = (c.sw, c.v);
        // The visible captions with them (one CC button): a global layer
        // shown or hidden in every scene as the closed captions go on or off. Checked
        // first: a bad one changes nothing.
        let layer = match (v["on"].as_bool(), v["layer"].as_u64()) {
            (Some(on), Some(g)) => {
                let g = u32::try_from(g).map_err(|_| "layer: a global layer's id")?;
                if !sw.global_layers().iter().any(|l| l.id == g) {
                    return Err(format!("no global layer {g}"));
                }
                Some((g, on))
            }
            _ => None,
        };
        sw.captions(v["on"].as_bool(), v["clear_after"].as_f64());
        if let Some((g, on)) = layer {
            sw.global_layer_visible(g, on)?;
            self.save_scenes();
        }
        // From a captions source (G2), or "" for none.
        if let Some(f) = v["from"].as_str() {
            sw.captions_from(Some(f.to_owned()));
        }
        Ok(json!({}))
    }

    /// Independent mixes (§S.15): one added, {"format"} or {"width", "height"}, "name",
    /// "follow".
    pub(super) fn cmd_add_mix(&self, c: &Call<'_>) -> Result<Value, String> {
        let (sw, v) = (c.sw, c.v);
        let (w, h) = match v["format"].as_str() {
            Some(f) => {
                // A size only ("1080x1920", "720p"): a mix runs at the program's rate.
                let f = if f.ends_with('p') {
                    format!("{f}30")
                } else if !f.contains('@') {
                    format!("{f}@30")
                } else {
                    f.to_owned()
                };
                let (w, h, _) = parse_format(&f).ok_or("format: WxH, 1080p, 2160p…")?;
                (w, h)
            }
            None => (
                v["width"].as_u64().ok_or("width")? as usize,
                v["height"].as_u64().ok_or("height")? as usize,
            ),
        };
        let name = v["name"].as_str().unwrap_or("").trim();
        // `follow`: a version of the program in another shape (vertical, square).
        let id = if v["follow"].as_bool().unwrap_or(false) {
            sw.add_following_mix(name, w, h)
        } else {
            sw.add_mix(name, w, h)
        }
        .map_err(|e| e.to_string())?;
        self.save_mixes();
        Ok(json!({"id": id}))
    }

    /// A mix removed: {"mix"}.
    pub(super) fn cmd_remove_mix(&self, c: &Call<'_>) -> Result<Value, String> {
        let r = c.sw.remove_mix(c.id("mix")?);
        self.save_mixes();
        done(r)
    }

    /// An input to a mix's program: {"mix", "id"}.
    pub(super) fn cmd_mix_program(&self, c: &Call<'_>) -> Result<Value, String> {
        done(c.sw.mix_program(c.id("mix")?, c.id("id")?))
    }

    /// An input to a mix's preview: {"mix", "id"}.
    pub(super) fn cmd_mix_preview(&self, c: &Call<'_>) -> Result<Value, String> {
        done(c.sw.mix_preview(c.id("mix")?, c.id("id")?))
    }

    /// A mix's cut: {"mix"}.
    pub(super) fn cmd_mix_cut(&self, c: &Call<'_>) -> Result<Value, String> {
        done(c.sw.mix_cut(c.id("mix")?))
    }

    /// A mix's take with its transition: {"mix"}.
    pub(super) fn cmd_mix_auto(&self, c: &Call<'_>) -> Result<Value, String> {
        done(c.sw.mix_auto(c.id("mix")?))
    }

    /// A mix's transition: {"mix", "kind", "duration", "soft"; a luma's "pattern",
    /// "invert"}.
    pub(super) fn cmd_mix_transition(&self, c: &Call<'_>) -> Result<Value, String> {
        let v = c.v;
        let name = v["kind"].as_str().unwrap_or("mix");
        let kind = if name == "luma" {
            Kind::Luma {
                pattern: c.id("pattern")?,
                soft: c.f("soft", 0.05).clamp(0.0, 1.0),
                invert: v["invert"].as_bool().unwrap_or(false),
            }
        } else {
            Kind::parse(name, c.f("soft", 0.05)).ok_or("kind: cut, mix, fade, wipe-…, luma")?
        };
        done(c.sw.mix_transition(c.id("mix")?, kind, c.f("duration", 1.0)))
    }
}
