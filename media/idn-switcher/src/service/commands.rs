//! The API's commands: the table of them by name, and the edit's way back taken around
//! each. Their handlers are in the sibling modules, by what they act on.

use super::*;

mod cues;
mod inputs;
mod output;
mod program;
mod scenes;
mod sound;
mod titles;

impl Service {
    /// One command (§S.8); its extra answer fields.
    /// Runs the command `cmd` with its JSON body (`POST /api/v1/<cmd>`'s): what it answers
    /// beside `ok`, or why not.
    pub fn command(&self, cmd: &str, v: &Value) -> Result<Value, String> {
        // A starter (G6, §S.32): its titles, timers and show added to what is here.
        if cmd == "starter" {
            return self.starter(v["name"].as_str().unwrap_or(""));
        }
        if cmd == "undo" || cmd == "redo" {
            return self.undo_redo(cmd == "undo");
        }
        // An edit of the setup: its way back, taken before it happens (§S.28).
        let record =
            UNDOABLE.contains(&cmd) && !self.replaying.load(std::sync::atomic::Ordering::Relaxed);
        let inverse = if record { self.inverse(cmd, v) } else { None };
        let r = self.command_inner(cmd, v);
        if record && let Ok(out) = &r {
            let step = if cmd == "add_input" {
                out["id"].as_u64().map(|id| Step {
                    what: format!("adding {}", self.label_of(id as u32)),
                    cmd: "remove_input".into(),
                    body: json!({"id": id}),
                })
            } else if cmd == "global_layer" && inverse.is_none() {
                // A new global layer: removed again.
                out["id"].as_u64().map(|id| Step {
                    what: "adding a global layer".into(),
                    cmd: "global_layer_remove".into(),
                    body: json!({"id": id}),
                })
            } else {
                inverse
            };
            if let Some(step) = step {
                let mut log = self.undo.lock_ok();
                // Edits of one cue in a row are one step back: the cue before the first.
                let same_cue = step.cmd == "cue_update"
                    && log
                        .back
                        .last()
                        .is_some_and(|b| b.cmd == "cue_update" && b.body["n"] == step.body["n"]);
                if !same_cue {
                    log.back.push(step);
                }
                let extra = log.back.len().saturating_sub(UNDO_STEPS);
                log.back.drain(..extra);
                log.forward.clear();
                drop(log);
                // The clients hear of it (the change itself may have answered them before
                // the step was kept).
                self.show_changed();
            }
        }
        if ["show_", "cue_", "pco_", "setup_"]
            .iter()
            .any(|p| cmd.starts_with(p))
        {
            self.show_changed();
        }
        // The inputs kept with the setup (§S.28).
        if r.is_ok()
            && matches!(
                cmd,
                "add_input" | "remove_input" | "rename_input" | "title" | "slideshow_set"
            )
        {
            self.save_sources();
        }
        r
    }

    pub(super) fn command_inner(&self, cmd: &str, v: &Value) -> Result<Value, String> {
        let Some(entry) = COMMANDS.iter().find(|e| e.name == cmd) else {
            return Err(format!("no command {cmd:?}"));
        };
        (entry.run)(
            self,
            &Call {
                name: cmd,
                v,
                sw: &self.sw,
            },
        )
    }
}

/// One command as its handler sees it: its name, its JSON body, the engine.
pub(super) struct Call<'a> {
    pub(super) name: &'a str,
    pub(super) v: &'a Value,
    pub(super) sw: &'a Arc<Switcher>,
}

impl Call<'_> {
    /// An input by id, or (for `id`) by its label: `{"input": "Camera 1"}` (or
    /// `"camera"`, or a label as `id`), as cues send it (lab 396-B).
    pub(super) fn id(&self, k: &str) -> Result<u32, String> {
        let v = self.v;
        if let Some(i) = v[k].as_u64() {
            // (Out of range is an error, not another input: 2^32 + 5 was input 5.)
            return u32::try_from(i).map_err(|_| format!("{k}: no such input"));
        }
        let label = if k == "id" {
            v["id"]
                .as_str()
                .or_else(|| v["input"].as_str())
                .or_else(|| v["camera"].as_str())
        } else if k == "scene" {
            v["scene"].as_str()
        } else {
            None
        };
        let Some(label) = label else {
            return Err(format!("{k}: a number"));
        };
        self.sw.state()["inputs"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|i| i["label"] == label)
            .and_then(|i| i["id"].as_u64())
            .map(|i| i as u32)
            .ok_or_else(|| format!("no input {label:?}"))
    }

    /// A number from the body as an `f32`, `d` when it is missing or not a number.
    pub(super) fn f(&self, k: &str, d: f64) -> f32 {
        self.v[k].as_f64().unwrap_or(d) as f32
    }
}

/// A command that answers nothing beside `ok`: its empty answer fields.
pub(super) fn done(r: Result<(), String>) -> Result<Value, String> {
    r.map(|()| json!({}))
}

/// A command's handler: its extra answer fields, or why not.
type Handler = fn(&Service, &Call<'_>) -> Result<Value, String>;

/// One command (§S.8): its name and its handler.
struct Entry {
    name: &'static str,
    run: Handler,
}

/// Every command `command_inner` runs (any other: "no command"). Who may run which, and
/// which a cue may, is decided before this ([`ADMIN_COMMANDS`](crate::show::ADMIN_COMMANDS),
/// [`cue_may_run`](crate::show::cue_may_run)).
/// The names of every command the table runs (the typed API's test holds them against
/// `Command::NAMES` and the schema).
#[cfg(test)]
pub(super) fn command_names() -> impl Iterator<Item = &'static str> {
    COMMANDS.iter().map(|e| e.name)
}

#[rustfmt::skip]
const COMMANDS: &[Entry] = &[
    // Inputs (inputs.rs): added (a stream, list, file, picture, title from a template or
    // any other source), removed, renamed; files and lists played; slideshows moved on;
    // filters, cameras and virtual shots.
    Entry { name: "add_input", run: Service::cmd_add_input },
    #[cfg(feature = "ffmpeg")]
    Entry { name: "list", run: Service::cmd_list },
    #[cfg(feature = "ffmpeg")]
    Entry { name: "list_items", run: Service::cmd_list_items },
    #[cfg(feature = "ffmpeg")]
    Entry { name: "media", run: Service::cmd_media },
    Entry { name: "filters", run: Service::cmd_filters },
    Entry { name: "camera", run: Service::cmd_camera },
    Entry { name: "ptz", run: Service::cmd_ptz },
    Entry { name: "virtual_view", run: Service::cmd_virtual_view },
    Entry { name: "slideshow", run: Service::cmd_slideshow },
    Entry { name: "slide", run: Service::cmd_slide },
    Entry { name: "keep_active", run: Service::cmd_keep_active },
    Entry { name: "remove_input", run: Service::cmd_remove_input },
    Entry { name: "rename_input", run: Service::cmd_rename_input },
    Entry { name: "audio_offset", run: Service::cmd_audio_offset },
    // Titles, their templates, and timers (titles.rs).
    Entry { name: "title", run: Service::cmd_title },
    Entry { name: "title_fields", run: Service::cmd_title_fields },
    Entry { name: "title_row", run: Service::cmd_title_row },
    Entry { name: "title_field_add", run: Service::cmd_title_field_add },
    Entry { name: "title_template", run: Service::cmd_title_template },
    Entry { name: "timer", run: Service::cmd_timer },
    // Scenes, global layers and the multiview (scenes.rs).
    Entry { name: "scene_item_sound", run: Service::cmd_scene_item_sound },
    Entry { name: "scene_items", run: Service::cmd_scene_items },
    Entry { name: "scene_layer_visible", run: Service::cmd_scene_layer_visible },
    Entry { name: "global_layer", run: Service::cmd_global_layer },
    Entry { name: "global_layer_remove", run: Service::cmd_global_layer_remove },
    Entry { name: "scene_snapshot", run: Service::cmd_scene_snapshot },
    Entry { name: "multiview_layout", run: Service::cmd_multiview_layout },
    Entry { name: "multiview", run: Service::cmd_multiview },
    Entry { name: "publish_program", run: Service::cmd_publish_program },
    Entry { name: "compositor_chroma", run: Service::cmd_compositor_chroma },
    // The program and the independent mixes: takes, transitions, captions (program.rs).
    Entry { name: "preview", run: Service::cmd_preview },
    Entry { name: "program", run: Service::cmd_program },
    Entry { name: "cut", run: Service::cmd_cut },
    Entry { name: "auto", run: Service::cmd_auto },
    Entry { name: "tbar", run: Service::cmd_tbar },
    Entry { name: "transition", run: Service::cmd_transition },
    Entry { name: "stinger", run: Service::cmd_stinger },
    Entry { name: "ftb", run: Service::cmd_ftb },
    Entry { name: "caption", run: Service::cmd_caption },
    Entry { name: "captions", run: Service::cmd_captions },
    Entry { name: "add_mix", run: Service::cmd_add_mix },
    Entry { name: "remove_mix", run: Service::cmd_remove_mix },
    Entry { name: "mix_program", run: Service::cmd_mix_program },
    Entry { name: "mix_preview", run: Service::cmd_mix_preview },
    Entry { name: "mix_cut", run: Service::cmd_mix_cut },
    Entry { name: "mix_auto", run: Service::cmd_mix_auto },
    Entry { name: "mix_transition", run: Service::cmd_mix_transition },
    // The program's sound and the monitor (sound.rs).
    Entry { name: "audio", run: Service::cmd_audio },
    Entry { name: "monitor", run: Service::cmd_monitor },
    Entry { name: "monitor_solo", run: Service::cmd_monitor_solo },
    // What leaves the switcher: screens, the format, streams, destinations, recordings
    // (output.rs).
    Entry { name: "screen", run: Service::cmd_screen },
    Entry { name: "stream_add", run: Service::cmd_stream_add },
    Entry { name: "format", run: Service::cmd_format },
    Entry { name: "destination_save", run: Service::cmd_destination_save },
    Entry { name: "destination_remove", run: Service::cmd_destination_remove },
    Entry { name: "go_live", run: Service::cmd_go_live },
    Entry { name: "iso_add", run: Service::cmd_iso_add },
    Entry { name: "stream_pause", run: Service::cmd_stream_pause },
    Entry { name: "stream_remove", run: Service::cmd_stream_remove },
    // Setups, the show and its cues, Planning Center (cues.rs).
    Entry { name: "setup_save", run: Service::cmd_setup_save },
    Entry { name: "setup_load", run: Service::cmd_setup_load },
    Entry { name: "setup_delete", run: Service::cmd_setup_delete },
    Entry { name: "cue_go", run: Service::cmd_cue_go },
    Entry { name: "cue_back", run: Service::cmd_cue_back },
    Entry { name: "cue_standby", run: Service::cmd_cue_standby_or_fire },
    Entry { name: "cue_fire", run: Service::cmd_cue_standby_or_fire },
    Entry { name: "show_set", run: Service::cmd_show_set },
    Entry { name: "cue_add", run: Service::cmd_cue_add },
    Entry { name: "cue_update", run: Service::cmd_cue_edit },
    Entry { name: "cue_delete", run: Service::cmd_cue_edit },
    Entry { name: "cue_move", run: Service::cmd_cue_edit },
    Entry { name: "show_new", run: Service::cmd_show_new_or_load },
    Entry { name: "show_load", run: Service::cmd_show_new_or_load },
    Entry { name: "show_save", run: Service::cmd_show_save_or_delete },
    Entry { name: "show_delete", run: Service::cmd_show_save_or_delete },
    Entry { name: "pco_login", run: Service::cmd_pco_login },
    Entry { name: "pco_logout", run: Service::cmd_pco_logout },
    Entry { name: "pco_plans", run: Service::cmd_pco_plans },
    Entry { name: "pco_import", run: Service::cmd_pco_import },
];
