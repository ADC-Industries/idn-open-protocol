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
    /// beside `ok`, or why not. A field the command doesn't have, or one of another kind than
    /// it takes, is refused, whichever way the command comes (HTTP, the push channel, a cue).
    pub fn command(&self, cmd: &str, v: &Value) -> Result<Value, String> {
        checked::check(cmd, v)?;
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

/// One command (§S.8): its name, its handler, who may run it, and what the service does
/// around it (said here, by the command, not in lists of names elsewhere).
struct Entry {
    name: &'static str,
    run: Handler,
    /// An administrator's: this machine's, the hosting program's or the switcher's own
    /// password's, never a site token's.
    admin: bool,
    /// A cue's switcher action may run it (§S.27).
    in_cues: bool,
    /// Undo covers it (§S.28): its way back is taken before it runs.
    undoable: bool,
    /// It changes the inputs kept with the setup (§S.28): they are saved after it.
    saves_sources: bool,
}

impl Entry {
    /// A command anyone who may change the switcher runs; in no cue unless
    /// [`in_cues`](Self::in_cues) says so.
    const fn operator(name: &'static str, run: Handler) -> Entry {
        Entry {
            name,
            run,
            admin: false,
            in_cues: false,
            undoable: false,
            saves_sources: false,
        }
    }

    /// An administrator's command: one that changes where the switcher connects or the
    /// credentials it keeps, or that answers a secret.
    const fn admin(name: &'static str, run: Handler) -> Entry {
        Entry {
            admin: true,
            ..Entry::operator(name, run)
        }
    }

    /// Never an administrator's: a show is saved data, and loading one must not change
    /// where the switcher connects, nor firing one bring out a stream key.
    const fn in_cues(self) -> Entry {
        assert!(!self.admin, "an administrator's command in cues");
        Entry {
            in_cues: true,
            ..self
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

/// How many of the table's commands are an administrator's.
const ADMINS: usize = {
    let (mut n, mut i) = (0, 0);
    while i < COMMANDS.len() {
        if COMMANDS[i].admin {
            n += 1;
        }
        i += 1;
    }
    n
};

/// The administrator's commands of the table (`Entry::admin`).
pub(crate) const ADMIN_NAMES: [&str; ADMINS] = {
    let mut names = [""; ADMINS];
    let (mut n, mut i) = (0, 0);
    while i < COMMANDS.len() {
        if COMMANDS[i].admin {
            names[n] = COMMANDS[i].name;
            n += 1;
        }
        i += 1;
    }
    names
};

/// Whether there is a command `cmd`: one of the table's, or `starter`, `undo` or `redo`,
/// which run before it is asked.
pub(crate) fn is_command(cmd: &str) -> bool {
    matches!(cmd, "starter" | "undo" | "redo") || entry(cmd).is_some()
}

/// Whether the table keeps `cmd` out of cues. (A name it doesn't have isn't.)
pub(crate) fn barred_from_cues(cmd: &str) -> bool {
    entry(cmd).is_some_and(|e| !e.in_cues)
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
/// which a cue may, is said here and checked before this
/// ([`ADMIN_COMMANDS`](crate::show::ADMIN_COMMANDS),
/// [`cue_may_run`](crate::show::cue_may_run)).
#[rustfmt::skip]
const COMMANDS: &[Entry] = &[
    // Inputs (inputs.rs): added (a stream, list, file, picture, title from a template or
    // any other source), removed, renamed; files and lists played; slideshows moved on;
    // filters, cameras and virtual shots.
    Entry::operator("add_input", Service::cmd_add_input).in_cues().undoable().saves_sources(),
    #[cfg(feature = "ffmpeg")]
    Entry::operator("list", Service::cmd_list).in_cues(),
    #[cfg(feature = "ffmpeg")]
    Entry::operator("list_items", Service::cmd_list_items).in_cues(),
    #[cfg(feature = "ffmpeg")]
    Entry::operator("media", Service::cmd_media).in_cues(),
    Entry::operator("filters", Service::cmd_filters).in_cues().undoable(),
    Entry::operator("camera", Service::cmd_camera).in_cues(),
    Entry::operator("ptz", Service::cmd_ptz).in_cues(),
    Entry::operator("virtual_view", Service::cmd_virtual_view).in_cues(),
    Entry::operator("slideshow", Service::cmd_slideshow).in_cues(),
    Entry::operator("slide", Service::cmd_slide).in_cues(),
    Entry::operator("keep_active", Service::cmd_keep_active).in_cues(),
    Entry::operator("remove_input", Service::cmd_remove_input).in_cues().undoable().saves_sources(),
    Entry::operator("rename_input", Service::cmd_rename_input).in_cues().undoable().saves_sources(),
    Entry::operator("input_delay", Service::cmd_input_delay).in_cues(),
    Entry::operator("input_fields", Service::cmd_input_fields).in_cues(),
    // Titles, their templates, and timers (titles.rs).
    Entry::operator("title", Service::cmd_title).in_cues().undoable().saves_sources(),
    Entry::operator("title_fields", Service::cmd_title_fields).in_cues(),
    Entry::operator("title_row", Service::cmd_title_row).in_cues(),
    Entry::operator("title_field_add", Service::cmd_title_field_add).in_cues(),
    Entry::operator("title_template", Service::cmd_title_template).in_cues(),
    Entry::operator("timer", Service::cmd_timer).in_cues(),
    // Scenes, global layers and the multiview (scenes.rs).
    Entry::operator("scene_item_sound", Service::cmd_scene_item_sound).in_cues(),
    Entry::operator("scene_items", Service::cmd_scene_items).in_cues().undoable(),
    Entry::operator("scene_layer_visible", Service::cmd_scene_layer_visible).in_cues(),
    Entry::operator("global_layer", Service::cmd_global_layer).in_cues().undoable(),
    Entry::operator("global_layer_remove", Service::cmd_global_layer_remove).in_cues().undoable(),
    Entry::operator("scene_snapshot", Service::cmd_scene_snapshot).in_cues(),
    Entry::operator("multiview_layout", Service::cmd_multiview_layout).in_cues(),
    Entry::operator("multiview", Service::cmd_multiview).in_cues(),
    Entry::operator("publish_program", Service::cmd_publish_program).in_cues(),
    Entry::operator("compositor_chroma", Service::cmd_compositor_chroma).in_cues(),
    Entry::operator("compositor_mixing", Service::cmd_compositor_mixing).in_cues(),
    Entry::operator("clock", Service::cmd_clock).in_cues(),
    Entry::operator("delay_memory", Service::cmd_delay_memory).in_cues(),
    Entry::operator("mdns_fallback", Service::cmd_mdns_fallback).in_cues(),
    // The program and the independent mixes: takes, transitions, captions (program.rs).
    Entry::operator("preview", Service::cmd_preview).in_cues(),
    Entry::operator("program", Service::cmd_program).in_cues(),
    Entry::operator("cut", Service::cmd_cut).in_cues(),
    Entry::operator("auto", Service::cmd_auto).in_cues(),
    Entry::operator("tbar", Service::cmd_tbar).in_cues(),
    Entry::operator("transition", Service::cmd_transition).in_cues(),
    Entry::operator("stinger", Service::cmd_stinger).in_cues(),
    Entry::operator("ftb", Service::cmd_ftb).in_cues(),
    Entry::operator("caption", Service::cmd_caption).in_cues(),
    Entry::operator("captions", Service::cmd_captions).in_cues(),
    Entry::operator("add_mix", Service::cmd_add_mix).in_cues(),
    Entry::operator("remove_mix", Service::cmd_remove_mix).in_cues(),
    Entry::operator("mix_program", Service::cmd_mix_program).in_cues(),
    Entry::operator("mix_preview", Service::cmd_mix_preview).in_cues(),
    Entry::operator("mix_cut", Service::cmd_mix_cut).in_cues(),
    Entry::operator("mix_auto", Service::cmd_mix_auto).in_cues(),
    Entry::operator("mix_transition", Service::cmd_mix_transition).in_cues(),
    // The program's sound, the outputs' last stage and the monitor (sound.rs).
    Entry::operator("audio", Service::cmd_audio).in_cues(),
    Entry::operator("last_stage", Service::cmd_last_stage).in_cues(),
    Entry::operator("monitor", Service::cmd_monitor).in_cues(),
    Entry::operator("monitor_solo", Service::cmd_monitor_solo).in_cues(),
    // What leaves the switcher: screens, the format, streams, destinations, recordings
    // (output.rs).
    Entry::operator("screen", Service::cmd_screen).in_cues(),
    Entry::operator("stream_add", Service::cmd_stream_add).in_cues(),
    Entry::operator("format", Service::cmd_format).in_cues(),
    Entry::admin("destination_save", Service::cmd_destination_save),
    Entry::admin("destination_remove", Service::cmd_destination_remove),
    Entry::operator("go_live", Service::cmd_go_live).in_cues(),
    Entry::operator("iso_add", Service::cmd_iso_add).in_cues(),
    Entry::operator("recordings", Service::cmd_recordings_place).in_cues(),
    Entry::operator("stream_pause", Service::cmd_stream_pause).in_cues(),
    Entry::operator("stream_remove", Service::cmd_stream_remove).in_cues(),
    Entry::operator("start_again_cancel", Service::cmd_start_again_cancel).in_cues(),
    Entry::operator("put_back", Service::cmd_put_back).in_cues(),
    Entry::operator("put_back_cancel", Service::cmd_put_back_cancel).in_cues(),
    // A masked address whole, for an administrator (address.rs).
    Entry::admin("address_whole", Service::cmd_address_whole),
    // Setups, the show and its cues, Planning Center (cues.rs).
    Entry::operator("setup_save", Service::cmd_setup_save).in_cues(),
    Entry::operator("setup_load", Service::cmd_setup_load).in_cues(),
    Entry::operator("setup_delete", Service::cmd_setup_delete).in_cues(),
    Entry::operator("cue_go", Service::cmd_cue_go),
    Entry::operator("cue_back", Service::cmd_cue_back),
    Entry::operator("cue_standby", Service::cmd_cue_standby_or_fire),
    Entry::operator("cue_fire", Service::cmd_cue_standby_or_fire),
    Entry::operator("show_set", Service::cmd_show_set).undoable(),
    Entry::operator("cue_add", Service::cmd_cue_add).undoable(),
    Entry::operator("cue_update", Service::cmd_cue_edit).undoable(),
    Entry::operator("cue_delete", Service::cmd_cue_edit).undoable(),
    Entry::operator("cue_move", Service::cmd_cue_edit).undoable(),
    Entry::operator("show_new", Service::cmd_show_new_or_load),
    Entry::operator("show_load", Service::cmd_show_new_or_load),
    Entry::operator("show_save", Service::cmd_show_save_or_delete),
    Entry::operator("show_delete", Service::cmd_show_save_or_delete),
    Entry::admin("pco_login", Service::cmd_pco_login),
    Entry::admin("pco_logout", Service::cmd_pco_logout),
    Entry::operator("pco_plans", Service::cmd_pco_plans),
    Entry::operator("pco_import", Service::cmd_pco_import),
];
