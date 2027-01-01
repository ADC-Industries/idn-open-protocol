//! Recording the desk and soundcheck (play recordings back through the channels). The
//! recordings' places, the desk's settings kept with each, their waveform data and their
//! moves: [`places`].

use super::*;

mod in_use;
mod places;
pub(super) use in_use::To;
pub(super) use places::{Places, recordings_dir, works_locked};
#[cfg(test)]
mod tests;

/// The desk's settings now as a recording keeps them (`desk.json`, `desk-end.json`): as a
/// snapshot holds them, with the IEM mixes and marks. `within`: the longest its plugins
/// are asked for their states (one not asked in time has the state it was last saved with).
fn desk_file(sh: &Shared, within: Option<Duration>) -> Result<Vec<u8>, String> {
    let (now, old) = snapshots::snapshot_form(sh, within);
    // (Not waited for: a recording's start or end has its turn here.)
    for o in &old {
        crate::said::say(crate::said::Said::Text(format!(
            "mixer: a recording's desk settings have a plugin's state from before: {}",
            o.json()
        )));
    }
    serde_json::to_vec_pretty(&now).map_err(|e| e.to_string())
}

/// The recorder taken out, its numbers left for the failure watch.
fn take_recorder(sh: &Shared) -> Option<crate::record::Recorder> {
    let mut slot = sh.recorder.lock_ok();
    let r = slot.take()?;
    problems::note_ended(sh, &r);
    Some(r)
}

/// The recording under way ended, its files finished, with the desk's settings as it
/// stops: how it went (`None`: none is under way). The one way a desk ends one, stopped by
/// hand or the desk stopping. `within`: [`desk_file`]'s; `taken` is run once no more sound
/// goes to it, before its files are finished.
pub(super) fn end_recording(
    sh: &Shared,
    within: Option<Duration>,
    taken: impl FnOnce(),
) -> Option<Value> {
    if sh.recorder.lock_ok().is_none() {
        return None;
    }
    // The desk's settings as it stops (§M.34), taken while it still records.
    let end = desk_file(sh, within).ok();
    // Busy until its files are finished (before, taken out first, the desk could end
    // while its writer still wrote the last seconds and the headers).
    let _busy = Busy::new(&sh.recording_busy);
    beside::recorder(sh, None);
    let r = take_recorder(sh)?;
    taken();
    Some(r.stop_with(end.as_deref()))
}

impl Console {
    /// Starts a multitrack recording (§M.13) of `channels` (from 1; `None`: those on the
    /// desk), each channel's input as it comes, into a new folder (`name`, or the date and
    /// time) where [`Console::recordings_dir`] says, in the desk's `record_format`, with
    /// the desk's settings (§M.34): the folder's name (`name` made safe for the disk, and
    /// with a number after it when there is one of that name). A channel the desk doesn't
    /// have is refused; one for the musicians' ears only, or with no input, isn't
    /// recorded. Refused while an export runs or
    /// waits: it takes the desk from its clock, and the recording would miss that time. And
    /// while the disk of where it goes isn't there: it went into the empty mount point.
    pub fn record_start(
        &self,
        channels: Option<Vec<usize>>,
        name: Option<&str>,
    ) -> Result<String, String> {
        self.record_start_as(channels, name, true)
    }

    /// [`record_start`](Self::record_start); with `wait` false it answers once the folder is
    /// there, and the recording's files are made behind it: a busy disk holds the answer up
    /// no longer. What the desk plays from the answer on is recorded (up to
    /// `record_buffer_s` of it wait for the files; more is silence, counted as blocks
    /// dropped). Files that can't be made then end the recording as an error while it runs
    /// does (the state's `record`, the problem `recorder_failed`), and `record_stop` takes the empty folder away.
    pub fn record_start_as(
        &self,
        channels: Option<Vec<usize>>,
        name: Option<&str>,
        wait: bool,
    ) -> Result<String, String> {
        let sh = &self.shared;
        // The files are made with the recorder's lock not held (the state takes it, and 64
        // WAV files on a slow disk take their time). Starts take turns on a lock of their own.
        let _one = sh.starting.lock_ok();
        if sh.recorder.lock_ok().is_some() {
            return Err("already recording".into());
        }
        // (`render` looks for a recording with `starting` held too: one of the two is first.)
        if sh.render.pending() {
            return Err(super::render::NO_RECORDING.into());
        }
        let (inputs, _) = sh.said.io();
        let active = asks::seen(sh).active;
        let s = sh.said.settings();
        let chosen: Vec<usize> = match channels {
            // Each channel once, in order: one given twice wrote two tracks into one file.
            Some(c) => {
                let n = s.channels.len();
                // (Left out without a word, a take lacked a channel asked for.)
                if let Some(c) = c.iter().find(|c| !(1..=n).contains(*c)) {
                    return Err(format!("channels: there is no channel {c} (1 to {n})"));
                }
                c.into_iter()
                    .map(|c| c - 1)
                    .collect::<std::collections::BTreeSet<_>>()
                    .into_iter()
                    .collect()
            }
            None => (0..s.channels.len())
                .filter(|&i| active.get(i) == Some(&true))
                .collect(),
        };
        // (Not those for the musicians' ears only, §M.32.)
        let tracks: Vec<crate::record::Track> = chosen
            .into_iter()
            .filter(|&i| !s.channels[s.lead_of(i)].iem_only)
            .filter_map(|i| {
                let c = &s.channels[i];
                let input = c.source.unwrap_or(i + 1).checked_sub(1)?;
                (input < inputs).then(|| crate::record::Track {
                    input,
                    channel: i + 1,
                    name: c.name.clone(),
                })
            })
            .collect();
        let root = self.recordings_dir();
        sh.places.ready(&root)?;
        std::fs::create_dir_all(&root).map_err(|e| format!("{}: {e}", root.display()))?;
        let block = sh.said.block();
        // The desk's settings as it starts, kept with it (§M.34).
        let setup = crate::record::Setup {
            format: crate::record::Format::of(&s.record_format).unwrap_or_default(),
            desk: Some(sh.cfg.name.clone()),
            settings: Some(desk_file(sh, None)?),
            gap_max_s: Some(s.record_gap_max_s),
            buffer_s: Some(s.record_buffer_s),
            buffer_mb: Some(s.record_buffer_mb),
            others: self.other_places(&root),
            later: !wait,
        };
        // Busy from its files' making to the recorder held (a rate restart waits: a bug
        // run).
        let _busy = Busy::new(&self.shared.recording_busy);
        let r = crate::record::Recorder::start_with(&root, name, tracks, sh.rate, block, &setup)
            .map_err(|e| e.to_string())?;
        let folder = r
            .dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let (waits_s, waits_mb) = r.waits().shown();
        let cut = match waits_s < s.record_buffer_s as f64 {
            true => format!(
                ", not the {} s of record_buffer_s: record_buffer_mb is {}",
                s.record_buffer_s, s.record_buffer_mb
            ),
            false => String::new(),
        };
        let intake = r.intake();
        *sh.recorder.lock_ok() = Some(r);
        // The clock's blocks go to it from here on.
        beside::recorder(sh, Some(intake));
        // Its mix moves written beside it (§M.35).
        self.moves_recording(true);
        self.bump();
        // (A log that takes no lines held up this answer, and the recording's end after it.)
        crate::said::say(crate::said::Said::Text(format!(
            "mixer: recording {folder}: up to {waits_s} s of its sound can wait for the disk, in \
             {waits_mb} MB of memory{cut}"
        )));
        Ok(folder)
    }

    /// For the tests: while this is held a recording's start and its end wait, as they do
    /// behind one whose disk hangs.
    #[cfg(test)]
    pub(crate) fn hold_recording_starts(&self) -> std::sync::MutexGuard<'_, ()> {
        self.shared.starting.lock_ok()
    }

    /// What `record_start` answers: the recording `folder`, and, while it goes on, how much
    /// of its sound can wait for its disk.
    pub(super) fn record_started(&self, folder: &str) -> Value {
        let mut answer = json!({ "recording": folder });
        let waits = {
            let r = self.shared.recorder.lock_ok();
            let r = r.as_ref();
            r.filter(|r| r.dir.file_name().is_some_and(|n| n == folder))
                .map(|r| r.waits().shown())
        };
        if let Some((s, mb)) = waits {
            answer["buffer_s"] = json!(s);
            answer["buffer_mb"] = json!(mb);
        }
        answer
    }

    /// [`record_stop`](Self::record_stop) that doesn't wait for the disk: the recording takes
    /// no more sound from the answer on, which is where it was then with `finishing` true;
    /// its files are finished behind it, and how that went is the event `record_finished`
    /// (what `record_stop` answers).
    pub fn record_stop_later(&self) -> Result<Value, String> {
        let sh = &self.shared;
        // (As `record_stop`: no recording starts until this one's moves take no more.)
        let one = sh.starting.lock_ok();
        if sh.recorder.lock_ok().is_none() {
            return Err("not recording".into());
        }
        let end = desk_file(sh, None).ok();
        let busy = BusyFor::new(sh.clone());
        beside::recorder(sh, None);
        let Some(r) = take_recorder(sh) else {
            return Err("not recording".into());
        };
        let moves = super::moves::MovesEnd::take(sh);
        drop(one);
        let mut st = r.status();
        st["finishing"] = json!(true);
        self.bump();
        let (sh, dir) = (sh.clone(), self.recordings_dir());
        let end_it = move || {
            if let Some(moves) = moves {
                moves.wait(&sh);
            }
            let st = r.stop_with(end.as_deref());
            drop(busy);
            let _ = sh.places.disks().there(&dir);
            let text = match st["error"].as_str() {
                Some(e) => format!("the recording has stopped: {e}"),
                None => "the recording's files are finished".to_owned(),
            };
            let level = if st["error"].is_null() {
                "ok"
            } else {
                "warning"
            };
            let mut st = st;
            st["recording"] = st["folder"].clone();
            sh.events.emit("record_finished", level, &text, st);
            sh.version.bump();
        };
        // (Not started: what it holds is let go of, and the recorder finishes its files as it
        // is dropped.)
        let thread = std::thread::Builder::new().name("idn-mixer-record-stop".into());
        if let Err(e) = thread.spawn(end_it) {
            idn_open_protocol::log::log(&format!("mixer: recording: no thread to end it: {e}"));
        }
        Ok(st)
    }

    /// Stops the recording, its files finished: how it went.
    pub fn record_stop(&self) -> Result<Value, String> {
        // (No recording starts until this one's moves are ended too: one started in between
        // had none written. Let go of before its files are finished: a disk that hangs then
        // holds up no other start.)
        let one = self.shared.starting.lock_ok();
        let taken = || {
            self.moves_recording(false);
            drop(one);
        };
        let st = end_recording(&self.shared, None, taken).ok_or("not recording")?;
        // (Its folder looked at with a recording in it: told by when its disk goes. Not
        // waited for: a disk that hangs held the answer until it was back.)
        let (disks, dir) = (self.shared.places.disks(), self.recordings_dir());
        let look = std::thread::Builder::new().name("idn-mixer-folder-look".into());
        let _ = look.spawn(move || {
            let _ = disks.there(&dir);
        });
        self.bump();
        Ok(st)
    }

    /// Plays recording `name` in place of the live inputs (§M.13), paused at its start;
    /// `None` goes back to the live inputs. One another desk is still making is followed
    /// as it grows (§M.36).
    pub fn soundcheck(&self, name: Option<&str>) -> Result<(), String> {
        let sh = &self.shared;
        let sc = match name {
            None => None,
            Some(n) => {
                let dir = self.recording_dir(n)?;
                self.not_in_use(&dir, To::Use)?;
                if crate::record::made_here(&dir) {
                    return Err(format!(
                        "{n} is still being recorded by this desk: stop the recording first \
                         (an offline desk follows one being made)"
                    ));
                }
                self.finish_left(&dir);
                // (Both would play in place of the same inputs.)
                if sh.player.lock_ok().is_some() {
                    return Err(super::player::BUSY_PLAYER.into());
                }
                let (block, inputs) = (sh.said.block(), sh.said.io().0);
                Some(
                    crate::record::Soundcheck::open(&dir, block, inputs, sh.rate)
                        .map_err(|e| e.to_string())?,
                )
            }
        };
        // (Before the one it was made on goes: where the hand let go is a place there. Ended
        // after, a control set and held was released at its last move.)
        self.moves_source_leaves();
        // The one before let go outside the lock: its drop joins its reader thread.
        let played = sc.as_ref();
        let played = played.map(|s| crate::desk::inputs_marked(&s.inputs, sh.said.io().0));
        let played = played.unwrap_or_default();
        let old = {
            let mut slot = sh.soundcheck.lock_ok();
            beside::soundcheck(sh, sc.as_ref());
            std::mem::replace(&mut *slot, sc)
        };
        drop(old);
        // Its inputs' channels are in use while it is loaded, routed or not.
        asks::put(sh, || Ask::Played(played.clone()));
        // An offline desk plays its mix moves (§M.35); an edit list open on another
        // recording is closed (§M.37).
        self.moves_source(name);
        self.edit_source();
        self.bump();
        Ok(())
    }

    /// Keeps channel `n`'s input live during the soundcheck (or not).
    pub fn soundcheck_live(&self, n: usize, live: bool) -> Result<(), String> {
        let sh = &self.shared;
        let s = sh.said.settings();
        let c = s.channels.get(n.wrapping_sub(1)).ok_or("no such channel")?;
        let input = c.source.unwrap_or(n).checked_sub(1);
        let input = input.ok_or("the channel has no input")?;
        let inputs = sh.said.io().0;
        let mut l = sh.live.lock_ok();
        l.resize(inputs, false);
        if let Some(x) = l.get_mut(input) {
            *x = live;
        }
        asks::put(sh, || Ask::Live(l.clone()));
        drop(l);
        self.bump();
        Ok(())
    }

    /// The soundcheck's transport: play, pause, locate, loop.
    pub fn soundcheck_transport(&self, t: crate::record::Transport) -> Result<(), String> {
        let sh = &self.shared;
        sh.soundcheck
            .lock_ok()
            .as_ref()
            .ok_or("no soundcheck loaded")?
            .transport(t);
        self.bump();
        Ok(())
    }

    /// The soundcheck's section loop (§M.13), `soundcheck_loop`'s body: `from` and `to`
    /// (seconds from the recording's start, or `{"marker": id}`), `speed` (0.5–1.5;
    /// absent: 1), `on` (false lets it go). The section is four of the stretcher's hops
    /// long at least.
    pub fn soundcheck_loop(&self, v: &Value) -> Result<(), String> {
        use crate::record::{Section, Transport};
        use crate::stretch::{SPEED_MAX, SPEED_MIN};
        let sh = &self.shared;
        let (dir, rate, frames, least, following) = {
            let g = sh.soundcheck.lock_ok();
            let sc = g.as_ref().ok_or("no soundcheck loaded")?;
            (
                sc.dir().to_owned(),
                sc.rate(),
                sc.frames(),
                sc.section_min(),
                sc.following(),
            )
        };
        let t = if v["on"].as_bool().unwrap_or(true) {
            let speed = match &v["speed"] {
                Value::Null => 1.0,
                s => s
                    .as_f64()
                    .filter(|s| (SPEED_MIN..=SPEED_MAX).contains(s))
                    .ok_or_else(|| format!("speed: {SPEED_MIN} to {SPEED_MAX}"))?,
            };
            // (The markers read with the soundcheck's lock let go: the state takes it.)
            let mut markers = None;
            let from = section_end(&v["from"], "from", rate, &dir, &mut markers)?;
            let to = section_end(&v["to"], "to", rate, &dir, &mut markers)?;
            // A recording being made (§M.36): the section wholly in what is there (an end
            // past a finished recording's is its end).
            if following && to > frames {
                return Err(format!(
                    "the recording is being made: the section must lie in what is there ({:.3} s)",
                    frames as f64 / f64::from(rate.max(1))
                ));
            }
            let (from, to) = (from.min(frames), to.min(frames));
            if from >= to {
                return Err("from: before to".into());
            }
            if to - from < least {
                return Err(format!(
                    "the section is too short to loop: {} ms at least",
                    (least * 1000).div_ceil(u64::from(rate.max(1)))
                ));
            }
            Transport::Section(Section { from, to, speed })
        } else {
            Transport::Release
        };
        let g = sh.soundcheck.lock_ok();
        g.as_ref()
            .filter(|sc| sc.dir() == dir.as_path())
            .ok_or("another soundcheck was loaded meanwhile")?
            .transport(t);
        drop(g);
        self.bump();
        Ok(())
    }
}

/// A section's end, `key` of `soundcheck_loop`: seconds from the recording's start, or
/// `{"marker": id}` (the markers of the recording in `dir` read into `markers` the first
/// time); recording frames at `rate`.
fn section_end(
    v: &Value,
    key: &str,
    rate: u32,
    dir: &std::path::Path,
    markers: &mut Option<Vec<crate::record::markers::Marker>>,
) -> Result<u64, String> {
    let what = || format!("{key}: seconds from the recording's start, or {{\"marker\": id}}");
    match v {
        Value::Number(n) => match n.as_f64() {
            Some(s) if s.is_finite() && s >= 0.0 => Ok((s * f64::from(rate)).round() as u64),
            _ => Err(what()),
        },
        Value::Object(o) => {
            let id = o.get("marker").and_then(Value::as_u64).ok_or_else(what)?;
            if markers.is_none() {
                let l = crate::record::markers::MarkerList::load(dir, rate)
                    .map_err(|e| format!("{key}: {e}"))?;
                *markers = Some(l.markers);
            }
            markers
                .as_deref()
                .unwrap_or_default()
                .iter()
                .find(|m| u64::from(m.id) == id)
                .map(|m| m.at_samples)
                .ok_or_else(|| format!("{key}: no marker {id} in this recording"))
        }
        _ => Err(what()),
    }
}

/// [`Busy`] for a thread that ends a recording behind its stop's answer.
struct BusyFor(Arc<Shared>);

impl BusyFor {
    fn new(sh: Arc<Shared>) -> BusyFor {
        sh.recording_busy
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        BusyFor(sh)
    }
}

impl Drop for BusyFor {
    fn drop(&mut self) {
        self.0
            .recording_busy
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// A count held while a recording starts or finishes.
struct Busy<'a>(&'a std::sync::atomic::AtomicUsize);

impl<'a> Busy<'a> {
    fn new(n: &'a std::sync::atomic::AtomicUsize) -> Busy<'a> {
        n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Busy(n)
    }
}

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}
