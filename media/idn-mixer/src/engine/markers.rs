//! Markers in the desk's recordings (§M.13): placed in the recording being made, or added,
//! changed and deleted on any recording; each change an event on the push channel
//! (`marker_added`, `marker_changed`, `marker_deleted`, with the recording and the
//! marker; `marker_wavs_failed` when a finished one's WAVs then couldn't be given them).
//! An offline desk following a recording another desk is making (§M.36) leaves its markers
//! to that desk, and tells their changes as it reads them.

use super::*;
use crate::record::markers::{self, Marker, MarkerFields, MarkerList, Store, Wavs};

/// The marker commands (run with who placed them, answered with the marker).
pub(super) fn is_marker_command(cmd: &str) -> bool {
    matches!(
        cmd,
        "record_marker" | "marker_add" | "marker_set" | "marker_delete"
    )
}

/// Who a marker is by: the caller's name, when it has one.
pub(super) fn by_of(who: &idn_web::Who) -> Option<&str> {
    Some(who.name.as_str()).filter(|n| !n.is_empty())
}

/// A place past a recording's end, refused.
fn past_end(len: u64, l: &MarkerList) -> String {
    format!(
        "at: past the recording's end ({:.3} s)",
        len as f64 / f64::from(l.rate.max(1))
    )
}

/// The recording being made: its markers' store and the sample it is at.
type BeingMade = (Arc<Store>, u64);

impl Console {
    /// A marker in the recording being made (§M.13), at the sample it is at now, less
    /// `ago_ms` (a press that came late); `by`: who placed it.
    pub fn record_marker(
        &self,
        fields: MarkerFields,
        ago_ms: Option<u64>,
        by: Option<&str>,
    ) -> Result<Marker, String> {
        // (The recorder let go before the file is written: the clock takes it every block.)
        let (store, now) = {
            let r = self.shared.recorder.lock_ok();
            let r = r.as_ref().ok_or("not recording")?;
            (r.markers.clone(), r.position())
        };
        let done = markers::place(
            &store,
            now,
            fields,
            ago_ms.unwrap_or(0),
            by.map(str::to_owned),
        )?;
        Ok(self.marker_event("marker_added", &store.dir, done))
    }

    /// A marker added to recording `recording` (its folder's name) at `at_s` seconds from
    /// its start: a finished one's or the one being made (not past its end, or where it is
    /// now).
    pub fn marker_add(
        &self,
        recording: &str,
        at_s: f64,
        fields: MarkerFields,
        by: Option<&str>,
    ) -> Result<Marker, String> {
        let (dir, live) = self.marker_target(recording)?;
        self.not_followed(&dir)?;
        let done = markers::change(&dir, live_ref(&live), |l, len| {
            let at = l.samples(at_s)?;
            if at > len {
                return Err(past_end(len, l));
            }
            l.add(at, fields, by.map(str::to_owned))
        })?;
        Ok(self.marker_event("marker_added", &dir, done))
    }

    /// Marker `id` of recording `recording` changed: the fields given (an empty name gives
    /// back "Marker N", an empty colour or kind and a null `data` clear them), and its
    /// place when `at_s` is given.
    pub fn marker_set(
        &self,
        recording: &str,
        id: u32,
        fields: MarkerFields,
        at_s: Option<f64>,
    ) -> Result<Marker, String> {
        let (dir, live) = self.marker_target(recording)?;
        self.not_followed(&dir)?;
        let done = markers::change(&dir, live_ref(&live), |l, len| {
            let at = at_s.map(|s| l.samples(s)).transpose()?;
            if at.is_some_and(|at| at > len) {
                return Err(past_end(len, l));
            }
            l.set(id, fields, at)
        })?;
        Ok(self.marker_event("marker_changed", &dir, done))
    }

    /// Marker `id` of recording `recording` deleted: it, as it was.
    pub fn marker_delete(&self, recording: &str, id: u32) -> Result<Marker, String> {
        let (dir, live) = self.marker_target(recording)?;
        self.not_followed(&dir)?;
        let done = markers::change(&dir, live_ref(&live), |l, _| l.delete(id))?;
        Ok(self.marker_event("marker_deleted", &dir, done))
    }

    /// The markers of recording `recording`, in order of their place.
    pub fn markers(&self, recording: &str) -> Result<Vec<Marker>, String> {
        let (dir, live) = self.marker_target(recording)?;
        match live {
            Some((store, _)) => Ok(store.markers()),
            None => MarkerList::load(&dir, 0)
                .map(|l| l.markers)
                .map_err(|e| e.to_string()),
        }
    }

    /// A marker command by name and JSON body (`POST /api/v1/<cmd>`), `by` who: the
    /// marker.
    pub(super) fn marker_command(
        &self,
        cmd: &str,
        v: &Value,
        by: Option<&str>,
    ) -> Result<Marker, String> {
        typed::parse(cmd, v)?;
        // (A null text is an empty one: cleared by `marker_set`.)
        let text = |k: &str| v.get(k).map(|x| x.as_str().unwrap_or("").to_owned());
        let fields = MarkerFields {
            name: text("name"),
            color: text("color"),
            kind: text("kind"),
            data: v.get("data").cloned(),
        };
        let recording = v["recording"].as_str().unwrap_or("");
        let id = || {
            v["id"]
                .as_u64()
                .and_then(|i| u32::try_from(i).ok())
                .ok_or("id: the marker's id")
        };
        match cmd {
            "record_marker" => self.record_marker(fields, v["ago_ms"].as_u64(), by),
            "marker_add" => {
                let at = v["at"]
                    .as_f64()
                    .ok_or("at: seconds from the recording's start")?;
                self.marker_add(recording, at, fields, by)
            }
            "marker_set" => self.marker_set(recording, id()?, fields, v["at"].as_f64()),
            "marker_delete" => self.marker_delete(recording, id()?),
            other => Err(format!("{other}: not a marker command")),
        }
    }

    /// Recording `recording`'s folder, and its markers' store and the sample it is at
    /// when it is the one being made.
    fn marker_target(&self, recording: &str) -> Result<(PathBuf, Option<BeingMade>), String> {
        // (In either place, §M.34.)
        let dir = self.recording_dir(recording)?;
        self.not_in_use(&dir, super::recording::To::Use)?;
        let live = self
            .shared
            .recorder
            .lock_ok()
            .as_ref()
            .filter(|r| r.dir == dir)
            .map(|r| (r.markers.clone(), r.position()));
        Ok((dir, live))
    }

    /// The event for a marker changed in the recording in `dir`, its `wavs` given it
    /// shortly after (an event of its own when they couldn't be), and the state moved on:
    /// the marker.
    fn marker_event(&self, name: &str, dir: &std::path::Path, (m, wavs): (Marker, Wavs)) -> Marker {
        let recording = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        say(&self.shared, name, &recording, &m);
        let events = self.shared.events.clone();
        wavs.later(move |e| {
            events.put(idn_web::problems::event(
                "marker_wavs_failed",
                "warning",
                &format!("The markers of {recording} are not in its WAV files: {e}"),
                json!({"recording": recording, "error": e}),
            ));
        });
        self.bump();
        m
    }

    /// Refused on an offline desk while another desk is making the recording in `dir`
    /// (the desk follows it, §M.36): that desk's marker commands place them.
    fn not_followed(&self, dir: &std::path::Path) -> Result<(), String> {
        if self.shared.cfg.offline
            && crate::record::being_made(dir)
            && !crate::record::made_here(dir)
        {
            return Err(FOLLOWED.into());
        }
        Ok(())
    }
}

/// What the marker commands on a desk following a recording being made are refused with.
const FOLLOWED: &str = "the recording is being made: add markers on its desk";

/// The event for marker `m` of `recording` changed (`name`: `marker_added`,
/// `marker_changed`, `marker_deleted`).
fn say(sh: &Shared, name: &str, recording: &str, m: &Marker) {
    let what = match name {
        "marker_added" => "added to",
        "marker_changed" => "changed in",
        _ => "deleted from",
    };
    let text = format!("Marker {:?} {what} {recording}", m.name);
    let fields = json!({"recording": recording, "marker": m});
    sh.events
        .put(idn_web::problems::event(name, "info", &text, fields));
}

/// The events for the markers of `recording` that changed from `before` to `after` (as
/// another desk changed them): those new, changed and gone. Whether there were any.
pub(super) fn say_changes(
    sh: &Shared,
    recording: &str,
    before: &[Marker],
    after: &[Marker],
) -> bool {
    let mut told = false;
    for m in after {
        let name = match before.iter().find(|b| b.id == m.id) {
            None => "marker_added",
            Some(b) if b != m => "marker_changed",
            Some(_) => continue,
        };
        say(sh, name, recording, m);
        told = true;
    }
    for b in before.iter().filter(|b| after.iter().all(|m| m.id != b.id)) {
        say(sh, "marker_deleted", recording, b);
        told = true;
    }
    told
}

/// The live store and sample as [`markers::change`] takes them.
fn live_ref(live: &Option<(Arc<Store>, u64)>) -> Option<(&Store, u64)> {
    live.as_ref().map(|(s, now)| (&**s, *now))
}
