//! The API's commands: the table of them by name, and the edit's way back taken around
//! each. Their handlers are in the sibling modules, by what they act on.

use super::*;

mod address;
mod cues;
mod inputs;
mod output;
mod program;
mod scenes;
mod sound;
mod titles;

impl Service {
    /// Runs the command `cmd` (§S.8) with its JSON body (`POST /api/v1/<cmd>`'s): what it answers
    /// beside `ok`, or why not.
    pub fn command(&self, cmd: &str, v: &Value) -> Result<Value, String> {
        self.run_command(cmd, v, true)
    }

    /// [`command`](Self::command); `edit`: an edit someone makes, its way back kept (not a
    /// step of an undo).
    pub(super) fn run_command(&self, cmd: &str, v: &Value, edit: bool) -> Result<Value, String> {
        // A starter (G6, §S.32): its titles, timers and show added to what is here.
        if cmd == "starter" {
            return self.starter(v["name"].as_str().unwrap_or(""));
        }
        if cmd == "undo" || cmd == "redo" {
            return self.undo_redo(cmd == "undo");
        }
        let entry = entry(cmd);
        // An edit of the setup: its way back, taken before it happens (§S.28).
        let record = edit && entry.is_some_and(|e| e.undoable);
        let inverse = if record { self.inverse(cmd, v) } else { None };
        // (An error can quote the address it was given: not its password.)
        let r = self.command_inner(cmd, v).map_err(|e| hide_in_text(&e, v));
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
        if r.is_ok() && entry.is_some_and(|e| e.saves_sources) {
            self.save_sources();
        }
        r
    }

    pub(super) fn command_inner(&self, cmd: &str, v: &Value) -> Result<Value, String> {
        let Some(entry) = entry(cmd) else {
            return Err(format!("no command {cmd:?}"));
        };
        (entry.run)(
            self,
            &Call {
                name: cmd,
                v,
                sw: &self.sw,
                uid: None,
            },
        )
    }

    /// `add_input` with `x`, an input as `sources.json` keeps it: under its uid.
    pub(super) fn add_saved_input(&self, x: &Value) -> Result<Value, String> {
        self.cmd_add_input(&self.call_of_saved(x))
    }

    /// As [`add_saved_input`](Self::add_saved_input), of a file input whose `file` is open.
    #[cfg(feature = "ffmpeg")]
    pub(super) fn add_saved_file(
        &self,
        x: &Value,
        file: super::media::OpenFile,
    ) -> Result<Value, String> {
        self.add_open_file(&self.call_of_saved(x), file)
    }

    fn call_of_saved<'a>(&'a self, x: &'a Value) -> Call<'a> {
        Call {
            name: "add_input",
            v: x,
            sw: &self.sw,
            uid: super::saved::uid_in(x),
        }
    }

    /// Sets an input's `field`, one of the settings kept for each input, by a command: a
    /// saved one that couldn't be given back is then forgotten.
    fn set_kept(
        &self,
        field: &'static str,
        id: u32,
        set: impl FnOnce() -> Result<(), String>,
    ) -> Result<Value, String> {
        let _one = self.applying.lock_ok();
        set()?;
        if self.unapplied.lock_ok().remove(&(field, id)).is_some() {
            self.show_changed();
        }
        Ok(json!({}))
    }
}

/// One command as its handler sees it: its name, its JSON body, the engine.
pub(super) struct Call<'a> {
    pub(super) name: &'a str,
    pub(super) v: &'a Value,
    pub(super) sw: &'a Arc<Switcher>,
    /// `add_input` of a saved input: its uid.
    pub(super) uid: Option<&'a str>,
}

impl Call<'_> {
    /// An input by id, or (for `id`) by its label: `{"input": "Camera 1"}` (or
    /// `"camera"`, or a label as `id`), as cues send it.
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
        self.sw
            .input_by_label(label)
            .ok_or_else(|| format!("no input {label:?}"))
    }

    /// The uid of the input `add_input` adds: the saved one's, else a new one.
    pub(super) fn uid(&self) -> String {
        self.uid.map_or_else(super::saved::new_uid, str::to_owned)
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

/// One command (§S.8): its name, its handler, and what the service does around it (said
/// here, by the command, not in lists of names elsewhere).
struct Entry {
    name: &'static str,
    run: Handler,
    /// Undo covers it (§S.28): its way back is taken before it runs.
    undoable: bool,
    /// It changes the inputs kept with the setup (§S.28): they are saved after it.
    saves_sources: bool,
}

impl Entry {
    const fn new(name: &'static str, run: Handler) -> Entry {
        Entry {
            name,
            run,
            undoable: false,
            saves_sources: false,
        }
    }

    const fn undoable(self) -> Entry {
        Entry {
            undoable: true,
            ..self
        }
    }

    const fn saves_sources(self) -> Entry {
        Entry {
            saves_sources: true,
            ..self
        }
    }
}

/// The command named `cmd` in [`COMMANDS`].
fn entry(cmd: &str) -> Option<&'static Entry> {
    COMMANDS.iter().find(|e| e.name == cmd)
}

/// The names of every command the table runs (the typed API's test holds them against
/// `Command::NAMES` and the schema).
#[cfg(test)]
pub(super) fn command_names() -> impl Iterator<Item = &'static str> {
    COMMANDS.iter().map(|e| e.name)
}

/// The names of the commands undo covers (`Entry::undoable`).
#[cfg(test)]
pub(super) fn undoable_names() -> impl Iterator<Item = &'static str> {
    COMMANDS.iter().filter(|e| e.undoable).map(|e| e.name)
}

/// Every command `command_inner` runs (any other: "no command"). Who may run which, and
/// which a cue may, is decided before this ([`ADMIN_COMMANDS`](crate::show::ADMIN_COMMANDS),
/// [`cue_may_run`](crate::show::cue_may_run)).
#[rustfmt::skip]
const COMMANDS: &[Entry] = &[
    // Inputs (inputs.rs): added (a stream, list, file, picture, title from a template or
    // any other source), removed, renamed; files and lists played; slideshows moved on;
    // filters, cameras and virtual shots.
    Entry::new("add_input", Service::cmd_add_input).undoable().saves_sources(),
    #[cfg(feature = "ffmpeg")]
    Entry::new("list", Service::cmd_list),
    #[cfg(feature = "ffmpeg")]
    Entry::new("list_items", Service::cmd_list_items),
    #[cfg(feature = "ffmpeg")]
    Entry::new("media", Service::cmd_media),
    Entry::new("filters", Service::cmd_filters).undoable(),
    Entry::new("camera", Service::cmd_camera),
    Entry::new("ptz", Service::cmd_ptz),
    Entry::new("virtual_view", Service::cmd_virtual_view),
    Entry::new("slideshow", Service::cmd_slideshow),
    Entry::new("slide", Service::cmd_slide),
    Entry::new("keep_active", Service::cmd_keep_active),
    Entry::new("remove_input", Service::cmd_remove_input).undoable().saves_sources(),
    Entry::new("rename_input", Service::cmd_rename_input).undoable().saves_sources(),
    Entry::new("input_delay", Service::cmd_input_delay),
    // Titles, their templates, and timers (titles.rs).
    Entry::new("title", Service::cmd_title).undoable().saves_sources(),
    Entry::new("title_fields", Service::cmd_title_fields),
    Entry::new("title_row", Service::cmd_title_row),
    Entry::new("title_field_add", Service::cmd_title_field_add),
    Entry::new("title_template", Service::cmd_title_template),
    Entry::new("timer", Service::cmd_timer),
    // Scenes, global layers and the multiview (scenes.rs).
    Entry::new("scene_item_sound", Service::cmd_scene_item_sound),
    Entry::new("scene_items", Service::cmd_scene_items).undoable(),
    Entry::new("scene_layer_visible", Service::cmd_scene_layer_visible),
    Entry::new("global_layer", Service::cmd_global_layer).undoable(),
    Entry::new("global_layer_remove", Service::cmd_global_layer_remove),
    Entry::new("scene_snapshot", Service::cmd_scene_snapshot),
    Entry::new("multiview_layout", Service::cmd_multiview_layout),
    Entry::new("multiview", Service::cmd_multiview),
    Entry::new("publish_program", Service::cmd_publish_program),
    Entry::new("compositor_chroma", Service::cmd_compositor_chroma),
    Entry::new("clock", Service::cmd_clock),
    // The program and the independent mixes: takes, transitions, captions (program.rs).
    Entry::new("preview", Service::cmd_preview),
    Entry::new("program", Service::cmd_program),
    Entry::new("cut", Service::cmd_cut),
    Entry::new("auto", Service::cmd_auto),
    Entry::new("tbar", Service::cmd_tbar),
    Entry::new("transition", Service::cmd_transition),
    Entry::new("stinger", Service::cmd_stinger),
    Entry::new("ftb", Service::cmd_ftb),
    Entry::new("caption", Service::cmd_caption),
    Entry::new("captions", Service::cmd_captions),
    Entry::new("add_mix", Service::cmd_add_mix),
    Entry::new("remove_mix", Service::cmd_remove_mix),
    Entry::new("mix_program", Service::cmd_mix_program),
    Entry::new("mix_preview", Service::cmd_mix_preview),
    Entry::new("mix_cut", Service::cmd_mix_cut),
    Entry::new("mix_auto", Service::cmd_mix_auto),
    Entry::new("mix_transition", Service::cmd_mix_transition),
    // The program's sound and the monitor (sound.rs).
    Entry::new("audio", Service::cmd_audio),
    Entry::new("monitor", Service::cmd_monitor),
    Entry::new("monitor_solo", Service::cmd_monitor_solo),
    // What leaves the switcher: screens, the format, streams, destinations, recordings
    // (output.rs).
    Entry::new("screen", Service::cmd_screen),
    Entry::new("stream_add", Service::cmd_stream_add),
    Entry::new("format", Service::cmd_format),
    Entry::new("destination_save", Service::cmd_destination_save),
    Entry::new("destination_remove", Service::cmd_destination_remove),
    Entry::new("go_live", Service::cmd_go_live),
    Entry::new("iso_add", Service::cmd_iso_add),
    Entry::new("stream_pause", Service::cmd_stream_pause),
    Entry::new("stream_remove", Service::cmd_stream_remove),
    // A masked address whole, for an administrator (address.rs).
    Entry::new("address_whole", Service::cmd_address_whole),
    // Setups, the show and its cues, Planning Center (cues.rs).
    Entry::new("setup_save", Service::cmd_setup_save),
    Entry::new("setup_load", Service::cmd_setup_load),
    Entry::new("setup_delete", Service::cmd_setup_delete),
    Entry::new("cue_go", Service::cmd_cue_go),
    Entry::new("cue_back", Service::cmd_cue_back),
    Entry::new("cue_standby", Service::cmd_cue_standby_or_fire),
    Entry::new("cue_fire", Service::cmd_cue_standby_or_fire),
    Entry::new("show_set", Service::cmd_show_set).undoable(),
    Entry::new("cue_add", Service::cmd_cue_add).undoable(),
    Entry::new("cue_update", Service::cmd_cue_edit).undoable(),
    Entry::new("cue_delete", Service::cmd_cue_edit).undoable(),
    Entry::new("cue_move", Service::cmd_cue_edit).undoable(),
    Entry::new("show_new", Service::cmd_show_new_or_load),
    Entry::new("show_load", Service::cmd_show_new_or_load),
    Entry::new("show_save", Service::cmd_show_save_or_delete),
    Entry::new("show_delete", Service::cmd_show_save_or_delete),
    Entry::new("pco_login", Service::cmd_pco_login),
    Entry::new("pco_logout", Service::cmd_pco_logout),
    Entry::new("pco_plans", Service::cmd_pco_plans),
    Entry::new("pco_import", Service::cmd_pco_import),
];
