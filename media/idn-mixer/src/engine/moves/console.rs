//! The desk's moves calls: the writer, recording and playing moves, and the commands.

use super::super::recording::To;
use super::*;

impl MovesEnd {
    /// The recorder's moves writer taken out, if there is one: no more moves go to it. (Not
    /// waited for: a stop that answers at once ends it behind its answer.)
    pub(in crate::engine) fn take(sh: &Shared) -> Option<MovesEnd> {
        let m = &sh.moves;
        let mut slot = m.writer.lock_ok();
        if !m.live.load(Ordering::Acquire) {
            return None;
        }
        m.capturing.store(false, Ordering::Release);
        m.live.store(false, Ordering::Release);
        slot.take().map(MovesEnd)
    }

    /// The writer ended, what it had written to the disk.
    pub(in crate::engine) fn wait(self, sh: &Shared) {
        let Writer {
            recording,
            tx,
            thread,
            ..
        } = self.0;
        drop(tx);
        // (Written as they came: nothing is kept in memory. A disk that takes nothing is
        // left to it.)
        if !idn_common::worker::join_within(thread, WRITER_WAIT) {
            let why = "the disk doesn't answer: the last moves may not be written";
            failed(&sh.events, &recording, why);
        }
    }
}

impl Console {
    /// The folder of this desk's local mix versions of the recording in the folder
    /// `recording` (§M.36, [`mv::local_dir`]).
    pub(in crate::engine) fn local_versions(&self, recording: impl AsRef<Path>) -> PathBuf {
        mv::local_dir(&versions_root(&self.shared), recording)
    }

    /// Refused but on an offline desk.
    pub(super) fn offline_only(&self) -> Result<(), String> {
        if self.shared.cfg.offline {
            Ok(())
        } else {
            Err("an offline desk's command (start one on the recording)".into())
        }
    }

    /// The writer started for the recording in `dir`: into its file (`file`), or kept in
    /// memory.
    pub(super) fn moves_writer_start(&self, dir: PathBuf, file: Option<mv::Appender>) {
        self.moves_writer_start_saving(dir, file, None);
    }

    /// As [`Self::moves_writer_start`], what is kept in memory also written by `save`
    /// every [`VERSION_SAVE_EVERY`].
    pub(super) fn moves_writer_start_saving(
        &self,
        dir: PathBuf,
        file: Option<mv::Appender>,
        save: Option<SaveKept>,
    ) {
        let sh = &self.shared;
        let m = &sh.moves;
        let mut slot = m.writer.lock_ok();
        if slot.is_some() {
            return;
        }
        let recording = name_of(&dir);
        let live = file.is_some();
        let (tx, rx) = sync_channel(QUEUE);
        let count = Arc::<AtomicU64>::default();
        let touched = Arc::<Mutex<Touched>>::default();
        *m.written.lock_ok() = Arc::clone(&count);
        m.dropped.store(0, Ordering::Relaxed);
        *m.touched.lock_ok() = Arc::clone(&touched);
        let (events, name) = (sh.events.clone(), recording.clone());
        let out = Out {
            file,
            kept: Vec::new(),
            count,
            say: Box::new(move |e| failed(&events, &name, &e)),
            said: false,
            save,
            saved: 0,
        };
        let rate = sh.rate;
        let spawned = std::thread::Builder::new()
            .name("idn-mixer-moves-writer".into())
            .spawn(move || writing(rx, rate, live, &touched, out));
        match spawned {
            Ok(thread) => {
                *slot = Some(Writer {
                    recording,
                    dir,
                    tx,
                    thread,
                });
                m.live.store(live, Ordering::Release);
                m.capturing.store(true, Ordering::Release);
            }
            Err(e) => failed(&sh.events, &recording, &e.to_string()),
        }
    }

    /// The recorder's writer ended, what it had written to the disk. Whether there was one
    /// (a touch's is left alone: [`Self::touch_ended`]).
    pub(super) fn moves_writer_end(&self) -> bool {
        let taken = MovesEnd::take(&self.shared);
        taken.map(|w| w.wait(&self.shared)).is_some()
    }

    /// The touch under way ended, put with those to be written. Never waits for the disk:
    /// its writer may be saving what it has, and gives its moves once it is done
    /// ([`Touch::settle`]). A recording's writer is left alone (a touch's end ended the
    /// writer of a recording started meanwhile).
    pub(super) fn touch_ended(&self) {
        let sh = &self.shared;
        let m = &sh.moves;
        let version = m.version.lock_ok().clone().map(|(n, _)| n);
        let mut slot = m.writer.lock_ok();
        if m.live.load(Ordering::Acquire) {
            return;
        }
        m.capturing.store(false, Ordering::Release);
        let Some(w) = slot.take() else {
            return;
        };
        *m.touched.lock_ok() = Arc::default();
        // (Where the hand lets go: a control set and held keeps its value to here. The
        // timeline doesn't switch until the touch is with those ended, which are moved then.)
        let on = m.timeline.lock_ok();
        let ends = stretches_at(sh).unwrap_or_default();
        // (Before the writer's place is let go: a ripple finds the touch in one or the
        // other. What the writer is sent ends with `w`.)
        m.unwritten.lock_ok().push(Touch {
            recording: w.recording,
            dir: w.dir,
            version,
            writer: Some(w.thread),
            moves: Vec::new(),
            ends,
            on: *on,
            why: None,
        });
    }

    /// The recording being made started (`true`) or stopped: its moves written with it.
    pub(in crate::engine) fn moves_recording(&self, on: bool) {
        let sh = &self.shared;
        if !on {
            self.moves_writer_end();
            return;
        }
        // A touch under way is written where it was made first: there is one writer (with
        // the touch's still there, none of the recording's moves were written).
        let _ = self.moves_record_end();
        let Some(dir) = sh.recorder.lock_ok().as_ref().map(|r| r.dir.clone()) else {
            return;
        };
        let file = mv::Appender::new(&dir, sh.rate);
        self.moves_writer_start(dir, Some(file));
    }

    /// The recording loaded is about to be replaced: on an offline desk, the touch on it ends
    /// here and is written into it.
    pub(in crate::engine) fn moves_source_leaves(&self) {
        if self.shared.cfg.offline {
            // (One that can't be written is kept and tried again, with a problem shown.)
            let _ = self.moves_record_end();
        }
    }

    /// The soundcheck loaded `name` (`None`: none): on an offline desk, the moves played
    /// back are its (on), and those made by hand on the one before are written into it.
    pub(in crate::engine) fn moves_source(&self, name: Option<&str>) {
        let m = &self.shared.moves;
        if !self.shared.cfg.offline {
            return;
        }
        let _ = self.moves_record_end();
        let src = name.and_then(|n| self.recording_dir(n).ok().map(|d| (n.to_owned(), d)));
        let now = own_settings(&self.shared);
        *m.fallback.lock_ok() = src
            .as_ref()
            .and_then(|(_, d)| Some((d.clone(), mv::value_of(&now).ok()?)));
        // The version open, where the recording loaded keeps it (one it doesn't have is
        // made locally, unless it is the same recording loaded again). A recording still
        // being made: never its recorded moves written, a version (`follow` when none is
        // open).
        if let Some((_, d)) = &src {
            let again = m.source.lock_ok().as_ref().is_some_and(|(_, b)| b == d);
            let open = m.version.lock_ok().clone();
            let name = open
                .as_ref()
                .map(|(n, _)| n.clone())
                .or_else(|| crate::record::being_made(d).then(|| mv::DEFAULT_VERSION.to_owned()));
            if let Some(n) = name {
                let kept = open.filter(|_| again).map_or(Store::Local, |(_, s)| s);
                let store = version_found(&self.shared, d, &n).unwrap_or(kept);
                *m.version.lock_ok() = Some((n, store));
            }
        }
        *m.source.lock_ok() = src;
        m.play.store(true, Ordering::Release);
        m.generation.fetch_add(1, Ordering::AcqRel);
        self.bump();
    }

    /// The desk stops: the playback ended, the moves being written finished.
    pub(in crate::engine) fn moves_stop(&self) {
        let m = &self.shared.moves;
        m.stop.store(true, Ordering::Release);
        idn_common::worker::join_taken(&m.follower);
        self.moves_writer_end();
        // (Also a touch that ended a moment before, and is being written.)
        let _ = self.moves_record_end();
    }

    /// The touch under way ended, and the moves made by hand written into their
    /// recording's before this returns: for each control touched, its moves from the first
    /// change to the last replaced. Those that can't be written are kept and tried again
    /// ([`save_touches`]); refused with why.
    pub(super) fn moves_record_end(&self) -> Result<(), String> {
        let sh = &self.shared;
        if sh.moves.live.load(Ordering::Acquire) {
            return Ok(());
        }
        self.touch_ended();
        let _turn = touch_turn(sh);
        write_touches(sh)
    }

    /// The recording in `dir`'s rate (the desk's when it doesn't say).
    pub(super) fn moves_rate(&self, dir: &Path) -> u32 {
        rate_of(&self.shared, dir)
    }

    /// [`change_version`].
    pub(super) fn version_change(
        &self,
        dir: &Path,
        name: &str,
        f: impl FnOnce(&mut Version) -> Result<(), String>,
    ) -> Result<usize, String> {
        change_version(&self.shared, dir, name, f)
    }

    /// [`change_moves`].
    pub(super) fn moves_change(
        &self,
        dir: &Path,
        f: impl FnOnce(&mut Log) -> Result<(), String>,
    ) -> Result<usize, String> {
        change_moves(&self.shared, dir, f)
    }

    /// Recording `recording`'s mix moves (§M.35) from `from` to `to` seconds (both in;
    /// default the whole), of `sel` only: `{"rate", "base", "moves": [{"at", "at_s",
    /// "set"}], "truncated"}` (at most 5000).
    pub fn moves(
        &self,
        recording: &str,
        from: Option<f64>,
        to: Option<f64>,
        sel: &Select,
        version: Option<&str>,
    ) -> Result<Value, String> {
        let dir = self.recording_dir(recording)?;
        touches_written(&self.shared, &dir);
        let rate = self.moves_rate(&dir);
        if let Some(n) = version {
            let found = version_found(&self.shared, &dir, n);
            let v = match found {
                Some(s) => Version::load(places(&self.shared, &dir).dir(s), n, rate)
                    .map_err(|e| format!("version: {e}"))?,
                None => None,
            }
            .ok_or_else(|| format!("version: the recording has no mix version {n}"))?;
            let at = Log::new(v.rate);
            let span = |s: Option<f64>, or: u64| s.map_or(Ok(or), |s| at.samples(s));
            let (a, b) = (
                span(from, 0).map_err(|e| format!("from: {e}"))?,
                span(to, u64::MAX).map_err(|e| format!("to: {e}"))?,
            );
            let (mut lines, truncated) = v.select(a, b, sel, mv::ANSWER_MAX);
            for l in &mut lines {
                l["at_s"] = json!(at.secs(l["at"].as_u64().unwrap_or(0)));
            }
            return Ok(json!({"rate": v.rate, "base": mv::FILE, "version": v.name,
                "store": found.map(Store::name), "moves": lines, "truncated": truncated}));
        }
        let log = Log::load(&dir, rate)
            .map_err(|e| format!("{}: {e}", mv::FILE))?
            .unwrap_or_else(|| Log::new(rate));
        let span = |s: Option<f64>, or: u64| s.map_or(Ok(or), |s| log.samples(s));
        let (a, b) = (
            span(from, 0).map_err(|e| format!("from: {e}"))?,
            span(to, u64::MAX).map_err(|e| format!("to: {e}"))?,
        );
        let (moves, truncated) = log.select(a, b, sel, mv::ANSWER_MAX);
        let moves: Vec<Value> = moves
            .into_iter()
            .map(|m| json!({"at": m.at, "at_s": log.secs(m.at), "set": m.set}))
            .collect();
        Ok(json!({"rate": log.rate, "base": log.base, "moves": moves, "truncated": truncated}))
    }

    /// Adds `changes` to recording `recording`'s moves, after taking out those `replace`
    /// names; refused while it is being recorded. The moves it has now.
    pub fn moves_set(
        &self,
        recording: &str,
        changes: &[MoveChange],
        replace: Option<&MovesSpan>,
        version: Option<&str>,
    ) -> Result<usize, String> {
        let dir = self.recording_dir(recording)?;
        self.not_in_use(&dir, To::Use)?;
        touches_written(&self.shared, &dir);
        if let Some(n) = version
            && !file_name_ok(n)
        {
            return Err("version: 1 to 40 letters, digits, - or _".into());
        }
        if version.is_none() {
            self.not_in_use(&dir, To::ChangeMoves)?;
        }
        if changes.len() > mv::ANSWER_MAX {
            return Err(format!("changes: at most {} at once", mv::ANSWER_MAX));
        }
        // (Each a patch the desk's settings take; a version's may release instead.)
        let mut check = serde_json::to_value(Settings::new(64)).map_err(|e| e.to_string())?;
        for c in changes {
            if c.set.is_null() && !c.release.is_empty() && version.is_some() {
                continue;
            }
            if !c.release.is_empty() && version.is_none() {
                return Err("release: a mix version's (give version)".into());
            }
            let ok = c.set.as_object().is_some_and(|o| !o.is_empty())
                && !mv::NOT_MIX.iter().any(|k| c.set.get(*k).is_some());
            if !ok {
                return Err("set: a merge patch of the desk's mix settings".into());
            }
            mv::apply(&mut check, &c.set);
        }
        serde_json::from_value::<Settings>(check)
            .map_err(|e| format!("set: not the desk's settings ({e})"))?;
        let place = |c: &MoveChange, at: &Log| match (c.at, c.at_s) {
            (Some(at), _) => Ok(at),
            (None, Some(s)) => at.samples(s).map_err(|e| format!("at_s: {e}")),
            (None, None) => Err("at or at_s: the move's place".to_owned()),
        };
        let span = |r: &MovesSpan, at: &Log| -> Result<(u64, u64, Select), String> {
            Ok((
                at.samples(r.from).map_err(|e| format!("from: {e}"))?,
                at.samples(r.to).map_err(|e| format!("to: {e}"))?,
                Select {
                    channel: r.channel,
                    control: r.control.clone(),
                },
            ))
        };
        if let Some(n) = version {
            return self.version_change(&dir, n, |v| {
                let at = Log::new(v.rate);
                let mut add = Vec::with_capacity(changes.len());
                for c in changes {
                    let t = place(c, &at)?;
                    if !c.set.is_null() {
                        add.push(VersionLine::Set {
                            at: t,
                            set: c.set.clone(),
                        });
                    }
                    let paths: Vec<Keys> = c
                        .release
                        .iter()
                        .map(|p| {
                            p.split('.')
                                .filter(|k| !k.is_empty())
                                .map(str::to_owned)
                                .collect::<Keys>()
                        })
                        .filter(|k| !k.is_empty())
                        .collect();
                    if !paths.is_empty() {
                        add.push(VersionLine::Release { at: t, paths });
                    }
                }
                if let Some(r) = replace {
                    let (a, b, sel) = span(r, &at)?;
                    v.remove(a, b, |k| sel.matches(k));
                }
                v.add(add);
                Ok(())
            });
        }
        self.moves_change(&dir, |log| {
            let mut add = Vec::with_capacity(changes.len());
            for c in changes {
                add.push(Move {
                    at: place(c, log)?,
                    set: c.set.clone(),
                });
            }
            if let Some(r) = replace {
                let (a, b, sel) = span(r, log)?;
                log.remove(a, b, |k| sel.matches(k));
            }
            log.add(add);
            Ok(())
        })
    }
}

impl Console {
    /// An offline desk's playback of the loaded recording's moves on or off (on when a
    /// recording is loaded); on, the desk is set as they have it where the soundcheck is.
    pub fn moves_play(&self, on: bool) -> Result<(), String> {
        self.offline_only()?;
        self.shared.moves.play.store(on, Ordering::Release);
        self.bump();
        Ok(())
    }

    /// An offline desk's changes made by hand while the soundcheck plays written into the
    /// loaded recording's moves ("touch"; off: ended, and written on a thread of its own).
    /// While on, a control changed by hand is left out of the playback for a second after
    /// each change. (Its end was answered once its moves were on the disk: seconds, on a
    /// slow one.) What can't be written is `moves_failed`, kept and tried again.
    pub fn moves_record(&self, on: bool) -> Result<(), String> {
        self.offline_only()?;
        if !on {
            self.touch_ended();
            save_touches_aside(&self.shared);
            self.bump();
            return Ok(());
        }
        let (_, dir) = self
            .shared
            .moves
            .source
            .lock_ok()
            .clone()
            .ok_or("no recording is loaded")?;
        self.not_in_use(&dir, To::Use)?;
        // (Into a mix version: written as the touch goes on, so a crash loses little;
        // each time where the version is kept then, so one moved meanwhile goes on in its
        // new place.)
        let open = self.shared.moves.version.lock_ok().clone();
        let save = open.map(|(n, _)| {
            let (dir, rate) = (dir.clone(), self.moves_rate(&dir));
            let sh = Arc::downgrade(&self.shared);
            Box::new(move |kept: &mut [Stretch], last: Option<&Rippled>| {
                let Some(sh) = sh.upgrade() else {
                    return Ok(());
                };
                // (On the timeline the moves are on: the soundcheck may not play on it yet.)
                let (mut ends, on) = on_timeline(&sh, stretches_at).unwrap_or_default();
                for (_, end) in &mut ends {
                    *end = last.map_or(*end, |r| r.placed(on, &[], *end));
                }
                note_ends(kept, &ends);
                let turn = EDITS.of(&dir);
                let _turn = turn.lock_ok();
                let places = places(&sh, &dir);
                let at = places.dir(version_target(&sh, &dir, &n));
                let edit = super::edit::open_on_dir(&sh, &dir).map(|(l, _)| l.edit);
                version_edit(at, &n, rate, edit, |v| {
                    v.merge(kept);
                    Ok(())
                })
                .map(|_| ())
            }) as SaveKept
        });
        // (No recording starts, nor stops, between this look and the touch's writer: a
        // touch started as a recording did took the one writer first, and none of the
        // recording's moves were written.)
        let _no_start = self.shared.starting.lock_ok();
        if self.shared.recorder.lock_ok().is_some()
            || self.shared.moves.live.load(Ordering::Acquire)
        {
            return Err("the desk is recording: its moves are written with that recording".into());
        }
        // (Nor while a ripple moves what lies on the timeline: its first moves would stay
        // where the old one had them.)
        let _no_ripple = rippling(&self.shared);
        self.moves_writer_start_saving(dir, None, save);
        self.bump();
        Ok(())
    }

    /// An offline desk's playback leaves `sel` (a channel, a control on a channel or on
    /// all) to the hand (`on`), or plays it again; `on: false` with neither: all played
    /// again.
    pub fn moves_ignore(&self, sel: Select, on: bool) -> Result<(), String> {
        self.offline_only()?;
        if let Some(n) = sel.channel {
            let channels = self.shared.said.shape().0;
            if n == 0 || n > channels {
                return Err(format!("channel: 1 to {channels}"));
            }
        }
        let mut l = self.shared.moves.ignore.lock_ok();
        if sel.all() {
            if on {
                return Err("channel or control: what to mix by hand".into());
            }
            l.clear();
        } else if on {
            if !l.contains(&sel) {
                l.push(sel);
            }
        } else {
            l.retain(|s| *s != sel);
        }
        drop(l);
        self.bump();
        Ok(())
    }

    /// The moves in the state: `{recording, count, play, record, ignore, dropped}` (the
    /// recording being made on a live desk, the one loaded on an offline desk; there with
    /// `version` and its `store`, `"local"` or `"library"`, and `saving`: a touch that ended
    /// isn't on the disk yet); null with neither.
    pub fn moves_state(&self) -> Value {
        let m = &self.shared.moves;
        let writing = m.writer.lock_ok().as_ref().map(|w| w.recording.clone());
        let dropped = m.dropped.load(Ordering::Relaxed);
        let written = m.written.lock_ok().load(Ordering::Relaxed);
        if !self.shared.cfg.offline || m.live.load(Ordering::Acquire) {
            return writing.map_or(Value::Null, |r| {
                json!({"recording": r, "count": written,
                    "play": false, "record": true, "ignore": [], "dropped": dropped})
            });
        }
        let Some((name, _)) = m.source.lock_ok().clone() else {
            return Value::Null;
        };
        let open = m.version.lock_ok().clone();
        json!({
            "recording": name,
            "version": open.as_ref().map(|(n, _)| n),
            "store": open.as_ref().map(|(_, s)| s.name()),
            "count": m.loaded.load(Ordering::Relaxed),
            "play": m.play.load(Ordering::Relaxed),
            "record": writing.is_some(),
            "recorded": writing.map(|_| written),
            "saving": saving(&self.shared),
            "ignore": *m.ignore.lock_ok(),
            "dropped": dropped,
        })
    }

    /// A moves command by name and JSON body (`POST /api/v1/<cmd>`): its answer (`moves`'
    /// moves, `{"count"}` for `moves_set`, else `{}`).
    pub(in crate::engine) fn moves_command(&self, cmd: &str, v: &Value) -> Result<Value, String> {
        use typed::Command as C;
        match typed::parse(cmd, v)? {
            C::Moves {
                recording,
                from,
                to,
                channel,
                control,
                version,
            } => self.moves(
                &recording,
                from,
                to,
                &Select { channel, control },
                version.as_deref(),
            ),
            C::MovesSet {
                recording,
                changes,
                replace,
                version,
            } => self
                .moves_set(&recording, &changes, replace.as_ref(), version.as_deref())
                .map(|n| json!({ "count": n })),
            C::MixOpen { name, store } => {
                let store = match store.as_deref() {
                    Some(s) => Some(Store::parse(s).ok_or("store: \"local\" or \"library\"")?),
                    None => None,
                };
                self.mix_open(name.as_deref(), store).map(|()| json!({}))
            }
            C::MixDelete { recording, name } => {
                self.mix_delete(&recording, &name).map(|()| json!({}))
            }
            C::MixStore {
                recording,
                name,
                to,
                replace,
            } => {
                let to = Store::parse(&to).ok_or("to: \"library\" or \"local\"")?;
                self.mix_store(recording.as_deref(), &name, to, replace.unwrap_or(false))
                    .map(|()| json!({}))
            }
            C::MovesPlay { on } => self.moves_play(on).map(|()| json!({})),
            C::MovesRecord { on } => self.moves_record(on).map(|()| json!({})),
            C::MovesIgnore {
                channel,
                control,
                on,
            } => self
                .moves_ignore(Select { channel, control }, on)
                .map(|()| json!({})),
            _ => Err(format!("{cmd}: not a moves command")),
        }
    }

    /// A moves command run for `who`, answered and written in the audit; `None` for
    /// another command.
    pub(in crate::engine) fn moves_answer_as(
        &self,
        who: &idn_web::Who,
        cmd: &str,
        v: &Value,
    ) -> Option<Result<Value, String>> {
        if !is_moves_command(cmd) {
            return None;
        }
        let done = self.permits(who, cmd, v).and_then(|()| {
            if self.locked() && !works_locked(cmd) {
                Err("the desk is locked".to_owned())
            } else {
                self.moves_command(cmd, v)
            }
        });
        self.audit
            .record(who, cmd, v, done.as_ref().err().map(String::as_str));
        Some(done)
    }
}
