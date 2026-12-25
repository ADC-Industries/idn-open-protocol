//! The desk's moves calls: the writer, recording and playing moves, and the commands.

use super::*;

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

    /// Whether the recording in `dir` is being made: by this desk, or (its growing mark)
    /// by another.
    pub(super) fn moves_recorded_now(&self, dir: &Path) -> bool {
        self.shared
            .recorder
            .lock_ok()
            .as_ref()
            .is_some_and(|r| r.dir.as_path() == dir)
            || crate::record::being_made(dir)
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
        m.written.store(0, Ordering::Relaxed);
        m.dropped.store(0, Ordering::Relaxed);
        m.touched.lock_ok().clear();
        let (events, name) = (sh.events.clone(), recording.clone());
        let out = Out {
            file,
            kept: Vec::new(),
            count: m.written.clone(),
            say: Box::new(move |e| failed(&events, &name, &e)),
            said: false,
            save,
            saved: 0,
        };
        let (rate, touched) = (sh.rate, m.touched.clone());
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

    /// The writer ended, what it had written to the disk: its recording, folder, and the
    /// moves it kept in memory. Only the recorder's (`live`) or only a touch's: `None`
    /// when the one running is the other (a touch's end ended the writer of a recording
    /// started meanwhile).
    pub(super) fn moves_writer_end(&self, live: bool) -> Option<(String, PathBuf, Vec<Move>)> {
        let m = &self.shared.moves;
        let w = {
            let mut slot = m.writer.lock_ok();
            if m.live.load(Ordering::Acquire) != live {
                return None;
            }
            m.capturing.store(false, Ordering::Release);
            m.live.store(false, Ordering::Release);
            slot.take()?
        };
        let Writer {
            recording,
            dir,
            tx,
            thread,
        } = w;
        drop(tx);
        let kept = thread.join().unwrap_or_default();
        Some((recording, dir, kept))
    }

    /// The recording being made started (`true`) or stopped: its moves written with it.
    pub(in crate::engine) fn moves_recording(&self, on: bool) {
        let sh = &self.shared;
        if !on {
            self.moves_writer_end(true);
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
        let t = m.follower.lock_ok().take();
        if let Some(t) = t {
            let _ = t.join();
        }
        if self.moves_writer_end(true).is_none() {
            let _ = self.moves_record_end();
        }
    }

    /// The moves made by hand written into their recording's: for each control touched,
    /// its moves from the first change to the last replaced.
    pub(super) fn moves_record_end(&self) -> Result<(), String> {
        if self.shared.moves.live.load(Ordering::Acquire) {
            return Ok(());
        }
        let _turn = touch_turn(&self.shared);
        // (Where the hand lets go: a control set and held keeps its value to here.)
        let until = soundcheck_at(&self.shared).unwrap_or(0);
        let Some((recording, dir, kept)) = self.moves_writer_end(false) else {
            return Ok(());
        };
        self.shared.moves.touched.lock_ok().clear();
        if kept.is_empty() {
            return Ok(());
        }
        let version = self.shared.moves.version.lock_ok().clone();
        match version {
            Some((n, _)) => self.version_change(&dir, &n, |v| {
                v.merge(&kept, until);
                Ok(())
            }),
            None if crate::record::being_made(&dir) => {
                Err("the recording is being made: open a mix version (mix_open)".into())
            }
            None => self.moves_change(&dir, |log| {
                log.merge(&kept);
                Ok(())
            }),
        }
        .map(|_| ())
        .inspect_err(|e| failed(&self.shared.events, &recording, e))
    }

    /// The recording in `dir`'s rate (the desk's when it doesn't say).
    pub(super) fn moves_rate(&self, dir: &Path) -> u32 {
        crate::record::Session::open(dir)
            .map(|s| s.rate)
            .unwrap_or(self.shared.rate)
    }

    /// Changes the mix version `name` of the recording in `dir` by `f`, where it is kept
    /// (made when it isn't there: [`version_target`]): read, changed and written whole,
    /// the one before kept as `.bak`; the playback reads the moves again. The lines it
    /// has now.
    pub(super) fn version_change(
        &self,
        dir: &Path,
        name: &str,
        f: impl FnOnce(&mut Version) -> Result<(), String>,
    ) -> Result<usize, String> {
        let rate = self.moves_rate(dir);
        let _turn = EDITS.lock_ok();
        let at = store_dir(&self.shared, dir, version_target(&self.shared, dir, name));
        let edit = super::edit::open_on_dir(&self.shared, dir).map(|(l, _)| l.edit);
        let n = version_edit(&at, name, rate, edit, f)?;
        self.shared.moves.generation.fetch_add(1, Ordering::AcqRel);
        self.bump();
        Ok(n)
    }

    /// Changes the moves of the recording in `dir` by `f`: the file read, changed and
    /// written whole (the one before kept as `moves.jsonl.bak`); the playback reads them
    /// again. The moves it has now.
    pub(super) fn moves_change(
        &self,
        dir: &Path,
        f: impl FnOnce(&mut Log) -> Result<(), String>,
    ) -> Result<usize, String> {
        let _turn = EDITS.lock_ok();
        let rate = crate::record::Session::open(dir)
            .map(|s| s.rate)
            .unwrap_or(self.shared.rate);
        let mut log = Log::load(dir, rate)
            .map_err(|e| format!("{}: {e}", mv::FILE))?
            .unwrap_or_else(|| Log::new(rate));
        f(&mut log)?;
        log.save(dir)
            .map_err(|e| format!("the moves couldn't be saved: {e}"))?;
        self.shared.moves.generation.fetch_add(1, Ordering::AcqRel);
        self.bump();
        Ok(log.moves.len())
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
        let rate = self.moves_rate(&dir);
        if let Some(n) = version {
            let found = version_found(&self.shared, &dir, n);
            let v = match found {
                Some(s) => Version::load(&store_dir(&self.shared, &dir, s), n, rate)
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
        self.not_moving(&dir)?;
        if let Some(n) = version
            && !mv::version_name_ok(n)
        {
            return Err("version: 1 to 40 letters, digits, - or _".into());
        }
        if version.is_none() && self.moves_recorded_now(&dir) {
            return Err(
                "the recording is being made: its moves are written as it records (a mix \
                 version can be written: version)"
                    .into(),
            );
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
    /// loaded recording's moves ("touch"; off: written now). While on, a control changed
    /// by hand is left out of the playback for a second after each change.
    pub fn moves_record(&self, on: bool) -> Result<(), String> {
        self.offline_only()?;
        if !on {
            self.moves_record_end()?;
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
        self.not_moving(&dir)?;
        // (Into a mix version: written as the touch goes on, so a crash loses little;
        // each time where the version is kept then, so one moved meanwhile goes on in its
        // new place.)
        let open = self.shared.moves.version.lock_ok().clone();
        let save = open.map(|(n, _)| {
            let (dir, rate) = (dir.clone(), self.moves_rate(&dir));
            let sh = Arc::downgrade(&self.shared);
            Box::new(move |kept: &[Move]| {
                let Some(sh) = sh.upgrade() else {
                    return Ok(());
                };
                let until = soundcheck_at(&sh).unwrap_or(0);
                let _turn = EDITS.lock_ok();
                let at = store_dir(&sh, &dir, version_target(&sh, &dir, &n));
                let edit = super::edit::open_on_dir(&sh, &dir).map(|(l, _)| l.edit);
                version_edit(&at, &n, rate, edit, |v| {
                    v.merge(kept, until);
                    Ok(())
                })
                .map(|_| ())
            }) as SaveKept
        });
        // (No recording starts, nor stops, between this look and the touch's writer: a
        // touch started as a recording did took the one writer first, and none of the
        // recording's moves were written.)
        let _no_start = super::super::recording::STARTING.lock_ok();
        if self.shared.recorder.lock_ok().is_some()
            || self.shared.moves.live.load(Ordering::Acquire)
        {
            return Err("the desk is recording: its moves are written with that recording".into());
        }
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
            let channels = self.shared.desk.lock_ok().shape().0;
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
    /// `version` and its `store`, `"local"` or `"library"`); null with neither.
    pub fn moves_state(&self) -> Value {
        let m = &self.shared.moves;
        let writing = m.writer.lock_ok().as_ref().map(|w| w.recording.clone());
        let dropped = m.dropped.load(Ordering::Relaxed);
        if !self.shared.cfg.offline || m.live.load(Ordering::Acquire) {
            return writing.map_or(Value::Null, |r| {
                json!({"recording": r, "count": m.written.load(Ordering::Relaxed),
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
            "recorded": writing.map(|_| m.written.load(Ordering::Relaxed)),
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
