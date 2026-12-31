//! A command run for somebody: what they may do, the desk's lock, the command's answer, and
//! the audit.

use super::*;

/// Whether command `cmd` runs while the desk is locked (§M.11): the lock itself, and a
/// musician's own IEM mix and which mix a phone plays (§M.26: the phones keep working
/// through a locked service),
/// asking a device to identify itself and measuring the round trip (§M.28; neither
/// changes the desk), a recording's markers (§M.13: they change no sound), and who is
/// on the OSC port (§M.38: a read).
pub fn works_locked(cmd: &str) -> bool {
    matches!(
        cmd,
        "lock"
            | "iem_mix"
            | "iem_playing"
            | "identify_input"
            | "identify_receiver"
            | "latency_test"
            | "osc_clients"
    ) || markers::is_marker_command(cmd)
        || player::works_locked(cmd)
        || recording::works_locked(cmd)
        || moves::works_locked(cmd)
        || edit::works_locked(cmd)
}

impl Console {
    /// A command run for `who`, written in the audit as theirs (HTTP, the push channel,
    /// OSC, a snapshot cue; §M.25). Locked (§M.11), only `lock`. Refused outside their
    /// scope ([`Console::permits`]: read-only, one bus); their front checks that first
    /// for its own answer (HTTP's 403).
    pub fn command_as(&self, who: &idn_web::Who, cmd: &str, v: &Value) -> Result<(), String> {
        let _apart = self.apart(cmd, v)?;
        let done = if let Err(e) = self.permits(who, cmd, v) {
            Err(e)
        } else if cmd == "iem_playing" {
            // (Whose phone it is matters: not a command of the desk's own.)
            self.iem_playing(who, v)
        } else if markers::is_marker_command(cmd) {
            // (Placed by them: a marker says who.)
            self.marker_command(cmd, v, markers::by_of(who)).map(|_| ())
        } else if self.locked() && !works_locked(cmd) {
            Err("the desk is locked".to_owned())
        } else if edit::is_edit_command(cmd) {
            // (Done by them: an edit's event says who.)
            self.edit_command(cmd, v, markers::by_of(who)).map(|_| ())
        } else {
            self.command(cmd, v)
        };
        if done.is_ok() && self.audited_later(who, cmd, v) {
            return done;
        }
        self.audit
            .record(who, cmd, v, done.as_ref().err().map(String::as_str));
        done
    }

    /// [`Console::command_as`] with the command's answer: `{"id"}` for `iem_mix_add` (the
    /// new mix's), `{"marker"}` for a marker command (§M.13: the marker as it is now, or
    /// as it was for `marker_delete`), `{"desk"}` for `recording_desk` (§M.34), a moves
    /// command's (§M.35), an edit command's (§M.37), `{"id"}` for `render` (the export's,
    /// §M.33), `{"recording"}` for `record_start` (its folder's name), how it went for
    /// `record_stop`, who is on the OSC port for
    /// `osc_clients` (§M.38), `{"states_old"}` for `snapshot_save` and `preset_save` when a
    /// plugin's state couldn't be read ([`Console::snapshot_save`]), else `{}`.
    pub fn command_answer_as(
        &self,
        who: &idn_web::Who,
        cmd: &str,
        v: &Value,
    ) -> Result<Value, String> {
        let _apart = self.apart(cmd, v)?;
        if markers::is_marker_command(cmd) {
            let done = self
                .permits(who, cmd, v)
                .and_then(|()| self.marker_command(cmd, v, markers::by_of(who)));
            self.audit
                .record(who, cmd, v, done.as_ref().err().map(String::as_str));
            return done.map(|m| json!({ "marker": m }));
        }
        if let Some(done) = self.recording_answer_as(who, cmd, v) {
            return done;
        }
        if let Some(done) = self.moves_answer_as(who, cmd, v) {
            return done;
        }
        if let Some(done) = self.edit_answer_as(who, cmd, v) {
            return done;
        }
        if cmd == "osc_clients" {
            // (A read: answered while locked too.)
            let done = self.permits(who, cmd, v).map(|()| self.osc_clients());
            self.audit
                .record(who, cmd, v, done.as_ref().err().map(String::as_str));
            return done;
        }
        if matches!(cmd, "render" | "record_start" | "record_stop") {
            let done = self.permits(who, cmd, v).and_then(|()| {
                if self.locked() && !works_locked(cmd) {
                    return Err("the desk is locked".to_owned());
                }
                typed::parse(cmd, v)?;
                match cmd {
                    "render" => self.render(v),
                    "record_start" => self
                        .record_start_command(v)
                        .map(|name| json!({ "recording": name })),
                    _ => self.record_stop_command(v),
                }
            });
            self.audit
                .record(who, cmd, v, done.as_ref().err().map(String::as_str));
            return done;
        }
        if matches!(cmd, "snapshot_save" | "preset_save") {
            let done = self.permits(who, cmd, v).and_then(|()| {
                if self.locked() {
                    return Err("the desk is locked".to_owned());
                }
                self.save_command(cmd, v)
            });
            self.audit
                .record(who, cmd, v, done.as_ref().err().map(String::as_str));
            return done.map(|old| {
                if old.is_empty() {
                    json!({})
                } else {
                    json!({ "states_old": old })
                }
            });
        }
        if cmd != "iem_mix_add" && cmd != "endpoint_add" && cmd != "latency_test" {
            return self.command_as(who, cmd, v).map(|()| json!({}));
        }
        if cmd == "latency_test" {
            // (Its answer is the measurement; a locked desk may still be measured.)
            let done = self
                .permits(who, cmd, v)
                .and_then(|()| self.latency_test(v));
            self.audit
                .record(who, cmd, v, done.as_ref().err().map(String::as_str));
            return done;
        }
        let done = if let Err(e) = self.permits(who, cmd, v) {
            Err(e)
        } else if self.locked() {
            Err("the desk is locked".to_owned())
        } else if let Err(e) = typed::parse(cmd, v) {
            Err(e)
        } else if cmd == "endpoint_add" {
            self.endpoint_add(v)
        } else {
            self.iem_mix_add(v["name"].as_str().unwrap_or(""), v["id"].as_str())
        };
        self.audit
            .record(who, cmd, v, done.as_ref().err().map(String::as_str));
        done.map(|id| json!({ "id": id }))
    }
}
