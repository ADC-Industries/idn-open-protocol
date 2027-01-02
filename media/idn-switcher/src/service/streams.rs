//! Recordings and streams the API starts.

use super::*;

impl Streams {
    pub(super) fn state(&self) -> Value {
        #[cfg(feature = "ffmpeg")]
        {
            Value::Array(
                self.statuses()
                    .into_iter()
                    .map(|(d, iso, mix)| self.dest_json(&d, iso, mix))
                    .collect(),
            )
        }
        #[cfg(not(feature = "ffmpeg"))]
        Value::Array(Vec::new())
    }

    /// The program's gateway and every own-encoder one's, those stopped whose files aren't
    /// finished too.
    #[cfg(feature = "ffmpeg")]
    pub(super) fn gateways(&self) -> Vec<Arc<idn_ffmpeg::gateway::Gateway>> {
        let mut v = vec![self.gateway.clone()];
        v.extend(self.isos.lock_ok().values().map(|i| i.gateway.clone()));
        v.extend(self.stopped.lock_ok().iter().map(|s| s.gateway.clone()));
        v
    }

    /// A gateway for a recording or stream of its own, its files' timecodes counted as those of
    /// all the switcher's recordings are.
    #[cfg(feature = "ffmpeg")]
    fn new_gateway(&self) -> Arc<idn_ffmpeg::gateway::Gateway> {
        let (ff, starts) = (self.ff.clone(), self.starts.clone());
        Arc::new(idn_ffmpeg::gateway::Gateway::with_start_clock(ff, starts))
    }

    /// Ends every recording and stream, all at once and within `within`: files finished,
    /// connections closed. A file that couldn't be finished is said (the log and
    /// `stream_failed`), and so is one still being written, whose mark stays: it isn't whole
    /// yet, and grows old by itself. Whether none was left so.
    #[cfg(feature = "ffmpeg")]
    pub(super) fn close(&self, within: Duration) -> bool {
        let gateways = self.gateways();
        std::thread::scope(|s| {
            for g in &gateways {
                s.spawn(move || g.close(within));
            }
        });
        self.stream_events(&self.statuses());
        let left: Vec<_> = gateways.iter().flat_map(|g| g.unfinished()).collect();
        for d in &left {
            let name = self.name_of(d.id, &d.target);
            let why = format!("its file wasn't finished within {} s", within.as_secs());
            let text = format!("{name}: {why}: what was written of it stays");
            idn_open_protocol::log::log(&format!("switcher: {text}"));
            let f = self.event_fields(d, json!({"error": why}));
            self.events.emit("stream_failed", "error", &text, f);
        }
        let mut recorded = std::mem::take(&mut *self.recorded.lock_ok());
        for d in &left {
            if let Some(r) = recorded.get_mut(&d.id) {
                std::mem::forget(r.mark.take());
            }
        }
        for mark in recorded.into_values().filter_map(|r| r.mark) {
            self.marks.clear(mark);
        }
        // (Before the program ends: a mark left makes the library wait for its file.)
        if !self.marks.finish(MARKS_WAIT) {
            idn_open_protocol::log::log(
                "switcher: the marks of its recordings stay a while: the library's disk doesn't answer",
            );
        }
        *self.version.lock_ok() += 1;
        left.is_empty()
    }

    /// The encoders running for the streams and recordings, each with those that share it.
    #[cfg(feature = "ffmpeg")]
    pub(super) fn encoders(&self) -> Vec<super::state_schema::Encoder> {
        let gateways = self.gateways();
        let running = gateways.iter().flat_map(|g| g.encoders());
        running
            .map(|e| super::state_schema::Encoder {
                id: e.id,
                codec: e.codec.name().to_owned(),
                size: e.size.map(|(w, h)| format!("{w}x{h}")),
                video_kbps: f64::from(e.video_kbps),
                own: e.own,
                streams: e.destinations,
            })
            .collect()
    }

    /// The fields `extra` of an event about the stream or recording `d`, with what says
    /// which it is.
    #[cfg(feature = "ffmpeg")]
    fn event_fields(&self, d: &idn_ffmpeg::gateway::DestinationStatus, extra: Value) -> Value {
        let mut v = json!({"destination": d.id, "name": self.name_of(d.id, &d.target)});
        // (The saved destination it was started from.)
        if let Some(s) = self.saved.lock_ok().get(&d.id) {
            v["saved"] = json!(s);
        }
        // (Where a recording's file is.)
        if !super::rules::is_stream_target(&d.target) {
            v["file"] = json!(d.target);
            v["place"] = json!(self.recorded.lock_ok().get(&d.id).and_then(|r| r.place));
        }
        // (The input recorded on its own.)
        if let Some((input, label, _)) = self.iso_of(d.id) {
            v["iso"] = json!(input);
            v["input_label"] = json!(label);
        }
        if let (Some(m), Value::Object(x)) = (v.as_object_mut(), extra) {
            m.extend(x);
        }
        v
    }

    /// Lets go of the stopped own-encoder recordings whose files are finished; one whose
    /// file couldn't be stays, shown as failed as the program's recordings are.
    #[cfg(feature = "ffmpeg")]
    fn drop_finished(&self) {
        let finished: Vec<Stopped> = {
            let mut stopped = self.stopped.lock_ok();
            let (finished, kept) = std::mem::take(&mut *stopped)
                .into_iter()
                .partition(|s| s.gateway.finishing() == 0 && s.gateway.status().is_empty());
            *stopped = kept;
            finished
        };
        // (Dropped with nothing locked: a gateway's end can wait for its disk.)
        drop(finished);
    }

    /// Every destination's status: the program's, then each own-encoder one's (with the
    /// input recorded on its own, or the mix).
    #[cfg(feature = "ffmpeg")]
    pub(super) fn statuses(
        &self,
    ) -> Vec<(
        idn_ffmpeg::gateway::DestinationStatus,
        Option<u32>,
        Option<u32>,
    )> {
        let mut v: Vec<_> = self
            .gateway
            .status()
            .into_iter()
            .map(|d| (d, None, None))
            .collect();
        for iso in self.isos.lock_ok().values() {
            v.extend(
                iso.gateway
                    .status()
                    .into_iter()
                    .map(|d| (d, iso.input, iso.mix)),
            );
        }
        for s in self.stopped.lock_ok().iter() {
            v.extend(s.gateway.status().into_iter().map(|d| (d, s.input, s.mix)));
        }
        v
    }

    /// A destination's health ([`health`]); an input's own recording's by what feeds it too
    /// ([`iso_health`]).
    #[cfg(feature = "ffmpeg")]
    fn health_of(&self, d: &idn_ffmpeg::gateway::DestinationStatus) -> (&'static str, String) {
        match self.iso_feed(d.id) {
            Some(feed) => iso_health(d, &feed),
            None => health(d),
        }
    }

    #[cfg(feature = "ffmpeg")]
    pub(super) fn dest_json(
        &self,
        d: &idn_ffmpeg::gateway::DestinationStatus,
        iso: Option<u32>,
        mix: Option<u32>,
    ) -> Value {
        use idn_ffmpeg::gateway::State;
        let state = state_name(&d.state);
        let error = match &d.state {
            State::Retrying(e) | State::Failed(e) => e.clone(),
            _ => String::new(),
        };
        let (level, why) = self.health_of(d);
        // The platform's answer typed (§S.37): `auth_expired`; and the encoder not keeping
        // up.
        let reason = super::problems::stream_reason(&error);
        let kind = if super::rules::is_stream_target(&d.target) {
            "stream"
        } else {
            "recording"
        };
        // Since when it is live (Unix seconds; null while not), for the timers.
        let live_since = {
            let mut since = self.live_since.lock_ok();
            if state == "live" {
                Some(
                    *since
                        .entry(d.id)
                        .or_insert_with(|| idn_common::epoch::now().as_secs()),
                )
            } else {
                since.remove(&d.id);
                None
            }
        };
        // A recording's disk: bytes free, and the share (for "hours left").
        let disk = (kind == "recording")
            .then(|| {
                let dir = std::path::Path::new(&d.target)
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or(std::path::Path::new("."));
                // (Never waited for: a share that stalls must not hold up the state.)
                idn_open_protocol::diag::free_space_seen(dir, DISK_LOOK)
            })
            .flatten();
        // Built as the state's type (`state_schema::Stream`), so the two agree.
        serde_json::to_value(super::state_schema::Stream {
            id: d.id,
            target: d.target.clone(),
            name: self.name_of(d.id, &d.target),
            // A stream (rtmp, rtmps, srt) or a recording (a file: it can be paused).
            kind: kind.to_owned(),
            state: state.to_owned(),
            error,
            reason: reason.map(str::to_owned),
            encode: d.encode,
            overloaded: d.skipping,
            bytes: d.bytes,
            reconnects: d.reconnects as u64,
            dropped: d.dropped,
            skipped_pictures: d.skipped_pictures + self.iso_of(d.id).map_or(0, |i| i.2),
            sound_move_ms: f64::from(d.sound_move_us) / 1000.0,
            sound_left_out: d.sound_left_out,
            sound_moved: u64::from(d.sound_moved),
            reduced: iso
                .filter(|_| state == "live")
                .and_then(|_| self.iso_reduced())
                .map(str::to_owned),
            disk_cuts: d.disk_cuts as u64,
            paused: d.paused,
            adaptive: d.adaptive,
            target_kbps: d.target_kbps as f64,
            video_kbps: d.video_kbps as f64,
            sent_kbps: d.sent_kbps as f64,
            lag_ms: d.lag_ms as f64,
            health: level.to_owned(),
            why,
            live_since,
            via: d.via.map(|a| a.to_string()),
            disk_free: disk.map(|x| x.0),
            disk_total: disk.map(|x| x.1),
            backup_of: self.pairs.lock_ok().get(&d.id).map(|p| json!(p)),
            place: (kind == "recording")
                .then(|| self.recorded.lock_ok().get(&d.id).and_then(|r| r.place))
                .flatten()
                .map(str::to_owned),
            recording_of: self.records.lock_ok().get(&d.id).map(|r| json!(r)),
            saved: self.saved.lock_ok().get(&d.id).cloned(),
            iso,
            mix,
            start_utc: d.start.as_ref().map(|s| s.utc(3)),
            start_timecode: d
                .start
                .as_ref()
                .map(|s| s.timecode.clone())
                .filter(|t| !t.is_empty()),
            sent_history: Vec::new(),
        })
        .unwrap_or_default()
    }

    /// A destination's name for people: its own, else the server's host or the file's name.
    pub(super) fn name_of(&self, id: u64, target: &str) -> String {
        if let Some(n) = self.names.lock_ok().get(&id) {
            return n.clone();
        }
        // No login in a name (the state reaches every client); `[v6]:port` and a bare
        // IPv6 address read as hosts.
        match idn_common::text::url_parts(target) {
            Some(p) => idn_common::net::split_host(p.host).0.to_owned(),
            None => std::path::Path::new(target)
                .file_name()
                .map_or(target.to_owned(), |f| f.to_string_lossy().into_owned()),
        }
    }

    /// Whether the saved destination `dest`, or a stream to its address `url`, runs now: not
    /// one that ended or failed.
    pub(super) fn is_running(&self, dest: &str, url: Option<&str>) -> bool {
        #[cfg(feature = "ffmpeg")]
        {
            let runs: Vec<u64> = self
                .statuses()
                .iter()
                .filter(|(d, _, _)| !matches!(state_name(&d.state), "failed" | "done"))
                .map(|(d, _, _)| d.id)
                .collect();
            let of = |map: &Mutex<std::collections::BTreeMap<u64, String>>, what: &str| {
                map.lock_ok()
                    .iter()
                    .any(|(id, w)| w == what && runs.contains(id))
            };
            of(&self.saved, dest) || url.is_some_and(|u| of(&self.urls, u))
        }
        #[cfg(not(feature = "ffmpeg"))]
        {
            let _ = (dest, url);
            false
        }
    }

    /// The streams and recordings that run now (not one that ended or failed), by id, and
    /// whether each is paused.
    pub(super) fn running(&self) -> std::collections::BTreeMap<u64, bool> {
        #[cfg(feature = "ffmpeg")]
        {
            self.statuses()
                .iter()
                .filter(|(d, _, _)| !matches!(state_name(&d.state), "failed" | "done"))
                .map(|(d, _, _)| (d.id, d.paused))
                .collect()
        }
        #[cfg(not(feature = "ffmpeg"))]
        std::collections::BTreeMap::new()
    }

    /// Whether an encoder skips pictures now (§S.37: the switcher overloaded).
    pub(super) fn skipping(&self) -> bool {
        #[cfg(feature = "ffmpeg")]
        {
            self.statuses().iter().any(|(d, _, _)| d.skipping)
        }
        #[cfg(not(feature = "ffmpeg"))]
        false
    }

    /// The typed events of the streams and recordings (§S.37), against the last look:
    /// `stream_auth_expired`, `stream_failed`, `dropped_frames` (packets dropped or pictures
    /// skipped since).
    #[cfg(feature = "ffmpeg")]
    fn stream_events(
        &self,
        ds: &[(
            idn_ffmpeg::gateway::DestinationStatus,
            Option<u32>,
            Option<u32>,
        )],
    ) {
        use idn_ffmpeg::gateway::State;
        let mut seen = self.seen.lock_ok();
        let mut moved = false;
        seen.retain(|id, _| ds.iter().any(|d| d.0.id == *id));
        for (d, _, _) in ds {
            let name = self.name_of(d.id, &d.target);
            let err = match &d.state {
                State::Retrying(e) | State::Failed(e) => e.as_str(),
                _ => "",
            };
            let state = state_name(&d.state);
            let (dropped0, skipped0, reason0, state0) =
                seen.get(&d.id)
                    .cloned()
                    .unwrap_or((d.dropped, d.skipped_pictures, None, ""));
            moved |= state != state0;
            let reason = reason_now(err, state, reason0);
            let f = |extra: Value| self.event_fields(d, extra);
            if reason.is_some() && reason0.is_none() {
                self.events.emit(
                    "stream_auth_expired",
                    "error",
                    &format!("{name}: the platform refused the stream's key or login ({err})"),
                    f(json!({"error": err})),
                );
            }
            if state == "failed" && state0 != "failed" {
                self.events.emit(
                    "stream_failed",
                    "error",
                    &format!("{name}: stopped: {err}"),
                    f(json!({"error": err})),
                );
            }
            let (dd, ds_) = (
                d.dropped.saturating_sub(dropped0),
                d.skipped_pictures.saturating_sub(skipped0),
            );
            if dd > 0 || ds_ > 0 {
                self.events.emit(
                    "dropped_frames",
                    "warning",
                    &format!("{name}: {dd} packets dropped, {ds_} pictures skipped"),
                    f(json!({"dropped": dd, "skipped_pictures": ds_,
                             "dropped_total": d.dropped, "skipped_total": d.skipped_pictures})),
                );
            }
            seen.insert(d.id, (d.dropped, d.skipped_pictures, reason, state));
        }
        drop(seen);
        // (One that went live or failed on its own moves the version, as a command does.)
        if moved {
            *self.version.lock_ok() += 1;
        }
    }

    /// One look at every stream's and recording's health (every 2 s, §S.30): a problem
    /// that lasts (or a lowered rate, at once) and its end are alerts, as is a recording's
    /// disk filling ([`problems::Watched`]).
    #[cfg(feature = "ffmpeg")]
    pub(super) fn watch(&self) {
        let now = Instant::now();
        let mut out: Vec<problems::Alert> = Vec::new();
        let mut room_again = false;
        self.drop_finished();
        let ds = self.statuses();
        self.stream_events(&ds);
        self.keep_marks(&ds);
        // Each one's sent rate, for its graph (the last two minutes).
        {
            let at = idn_common::epoch::now().as_secs();
            let mut h = self.history.lock_ok();
            h.retain(|id, _| ds.iter().any(|d| d.0.id == *id));
            for (d, _, _) in &ds {
                super::rules::push_sample(h.entry(d.id).or_default(), at, d.sent_kbps);
            }
        }
        {
            let mut w = self.watch.lock_ok();
            w.retain(|id, _| ds.iter().any(|d| d.0.id == *id));
            for (d, _, _) in &ds {
                let name = self.name_of(d.id, &d.target);
                let (level, why) = self.health_of(d);
                let e = w.entry(d.id).or_insert_with(problems::Watched::new);
                let lowered = d.adaptive && d.video_kbps < d.target_kbps;
                out.extend(e.health(&name, level, &why, lowered, now));
                // A recording's disk.
                let was_low = e.disk_is_low();
                if matches!(d.state, idn_ffmpeg::gateway::State::Failed(_)) {
                    e.disk_let_go();
                } else if let Some(dir) = recording_dir(&d.target)
                    && let Some((free, total)) =
                        idn_open_protocol::diag::free_space_seen(&dir, DISK_LOOK)
                {
                    out.extend(e.disk(&name, free, total));
                }
                room_again |= was_low && !e.disk_is_low();
            }
        }
        // (No alert, but a problem less in the state.)
        if room_again {
            *self.version.lock_ok() += 1;
        }
        for (level, text) in out {
            self.alert(level, &text);
        }
    }

    /// An alert (§S.30): to the log, and the Site Manager through the Node. (The state has
    /// each stream's `health` and `why`: its version moves.)
    #[cfg(feature = "ffmpeg")]
    fn alert(&self, level: &str, text: &str) {
        idn_open_protocol::log::log(&format!("alert ({level}): {text}"));
        *self.version.lock_ok() += 1;
        if let Some(n) = self.node.get() {
            let _ = n.alert(level, text);
        }
    }

    /// The folders a recording may be written in (§S.17a): as [`Media::roots`].
    pub(super) fn roots(&self) -> Vec<std::path::PathBuf> {
        allowed_roots(&self.roots, self.node.get().map(|n| &**n))
    }

    /// The file that `cmd` (`stream_add`, `iso_add`) with the body `v` records in, made
    /// (`None`: it records nothing), for [`add`](Self::add) or [`iso_add`](Self::iso_add).
    /// Its disk may take seconds to answer, or never do: with nothing held.
    pub(super) fn file_for(
        &self,
        sw: &Switcher,
        cmd: &str,
        v: &Value,
    ) -> Result<Option<NewFile>, String> {
        #[cfg(feature = "ffmpeg")]
        {
            // (What the command would refuse makes no file.)
            let file = if cmd == "iso_add" {
                Some(iso_in(sw, v)?.1)
            } else {
                known_fields("stream_add", v, STREAM_ADD_FIELDS, STREAM_ADD_HINTS)?;
                one_target(v)?;
                program_tracks(v)?;
                match v["url"].as_str() {
                    Some(u) => {
                        stream_destination(u).ok_or(URL_KINDS)?;
                        record_in(v)
                    }
                    None => v["file"].as_str(),
                }
            };
            file.map(|f| self.new_recording(f)).transpose()
        }
        // (The command says why it does nothing.)
        #[cfg(not(feature = "ffmpeg"))]
        {
            let _ = (sw, cmd, v);
            Ok(None)
        }
    }

    /// `stream_add` with the body `v`; `made`: its file ([`file_for`](Self::file_for)).
    pub(super) fn add(
        &self,
        sw: &Switcher,
        v: &Value,
        made: Option<NewFile>,
    ) -> Result<Value, String> {
        // A key it doesn't take is an error, not skipped (`width` gave the program's size).
        known_fields("stream_add", v, STREAM_ADD_FIELDS, STREAM_ADD_HINTS)?;
        one_target(v)?;
        #[cfg(feature = "ffmpeg")]
        {
            use idn_ffmpeg::gateway::Destination;
            // A recording with extra sound tracks (each chosen input's own sound): its own
            // encoder, fed the program's pictures and the sound with its tracks.
            let tracks = program_tracks(v)?;
            let mut made = made;
            let mut file_at = |f: &str| made.take().map_or_else(|| self.new_recording(f), Ok);
            // (A file made for a recording that then can't start goes again.)
            let mut file = None;
            let dest = if let Some(u) = v["url"].as_str() {
                stream_destination(u).ok_or(URL_KINDS)?
            } else if let Some(f) = v["file"].as_str() {
                let made = file_at(f)?;
                let path = made.path().to_path_buf();
                file = Some(made);
                Destination::MadeFile(path, container_of(f))
            } else {
                return Err("give url or file".into());
            };
            if !tracks.is_empty() {
                if !dest.is_file() {
                    return Err("tracks: for a file recording".into());
                }
                let (id, mut done) = self.add_tracks(sw, dest, &tracks, v)?;
                if let Some(f) = file {
                    self.keep_recording(id, f, &mut done);
                }
                return Ok(done);
            }
            // A stream: its rate follows the upload unless `adaptive` is false, sent from
            // `via` if given; a `backup` ingest beside it, from `backup_via` (§S.30).
            let opts = stream_options(v, "via", &dest)?;
            let backup = match v["backup"].as_str().filter(|b| !b.is_empty()) {
                Some(_) if dest.is_file() => {
                    return Err("backup: for a stream".into());
                }
                Some(b) => {
                    let d = stream_destination(b).ok_or("backup: rtmp://, rtmps:// or srt://")?;
                    let o = stream_options(v, "backup_via", &d)?;
                    Some((d, o))
                }
                None => None,
            };
            let record = match record_in(v) {
                Some(_) if dest.is_file() => {
                    return Err("record: for a stream".into());
                }
                // Its file checked before the stream starts (§S.17a).
                Some(r) => Some((r.to_owned(), file_at(r)?)),
                None => None,
            };
            let id = self.add_one(sw, dest, opts, v)?;
            let mut reply = json!({"id": id});
            if let Some(f) = file {
                self.keep_recording(id, f, &mut reply);
            }
            if let Some(url) = v["url"].as_str() {
                self.urls.lock_ok().insert(id, url.to_owned());
            }
            // What the stream sends, recorded as its encoder makes it (G4 part 3).
            if let Some((r, file)) = record {
                let to = Destination::MadeFile(file.path().to_path_buf(), container_of(&r));
                let made = self
                    .gateways()
                    .into_iter()
                    .find_map(|g| g.record_to(id, to.clone()).ok());
                match made {
                    Some(rec) => {
                        self.keep_recording(rec, file, &mut reply);
                        self.records.lock_ok().insert(rec, id);
                        reply["recording"] = json!(rec);
                    }
                    None => {
                        self.remove(id);
                        return Err("record: the stream's encode wasn't found".into());
                    }
                }
            }
            let name = name_in(v);
            if let Some(n) = name {
                self.names.lock_ok().insert(id, n.to_owned());
            }
            if let Some((d, o)) = backup {
                match self.add_one(sw, d, o, v) {
                    Ok(b) => {
                        self.pairs.lock_ok().insert(b, id);
                        if let Some(url) = v["backup"].as_str() {
                            self.urls.lock_ok().insert(b, url.to_owned());
                        }
                        if let Some(n) = name {
                            self.names.lock_ok().insert(b, format!("{n} (backup)"));
                        }
                        reply["backup"] = json!(b);
                    }
                    Err(e) => {
                        self.remove(id);
                        return Err(format!("backup: {e}"));
                    }
                }
            }
            *self.version.lock_ok() += 1;
            Ok(reply)
        }
        #[cfg(not(feature = "ffmpeg"))]
        {
            let _ = (sw, v, made);
            Err("built without FFmpeg: no streams".into())
        }
    }

    pub(super) fn remove(&self, id: u64) {
        // A stream's backup and its recording as sent go with it (§S.30).
        let mut backups: Vec<u64> = Vec::new();
        for map in [&self.pairs, &self.records] {
            let mut m = map.lock_ok();
            backups.extend(m.iter().filter(|p| *p.1 == id).map(|p| *p.0));
            m.retain(|k, v| *k != id && *v != id);
        }
        self.names.lock_ok().remove(&id);
        self.urls.lock_ok().remove(&id);
        self.saved.lock_ok().remove(&id);
        for b in backups {
            self.remove(b);
        }
        #[cfg(feature = "ffmpeg")]
        {
            // An ISO recording, or one of the program's.
            let iso = {
                let mut isos = self.isos.lock_ok();
                let iso = isos.remove(&id);
                // Its gateway kept until its file is finished ([`Self::drop_finished`]):
                // one that can't be is said, not lost with the gateway.
                if let Some(i) = &iso {
                    self.stopped.lock_ok().push(Stopped {
                        dest: i.dest,
                        input: i.input,
                        label: i.label.clone(),
                        skipped: i.tap.skipped(),
                        mix: i.mix,
                        gateway: i.gateway.clone(),
                    });
                }
                iso
            };
            if let Some(Iso {
                gateway, dest, tap, ..
            }) = iso
            {
                drop(tap); // no more pictures, then the file is finished
                gateway.remove(dest);
            } else {
                // The program's, or one beside a mix's stream in its gateway (its
                // recording as sent): ids are unique across gateways.
                for g in self.gateways() {
                    g.remove(id);
                }
            }
        }
        let _ = id;
        *self.version.lock_ok() += 1;
    }

    /// The program recorded with extra sound tracks: track 1 the stream's sound, then each
    /// of `tracks`' inputs' own sound, lined up with it. Its own encoder.
    #[cfg(feature = "ffmpeg")]
    pub(super) fn add_tracks(
        &self,
        sw: &Switcher,
        dest: idn_ffmpeg::gateway::Destination,
        tracks: &[u32],
        v: &Value,
    ) -> Result<(u64, Value), String> {
        use idn_ffmpeg::gateway::StreamSettings;
        // (Checked before the destination is opened with that many tracks; the tap
        // refuses more, too late for that.)
        if tracks.len() > 7 {
            return Err("at most 7 input tracks".into());
        }
        if let Some(t) = tracks.iter().find(|t| sw.label_of(**t).is_none()) {
            return Err(format!("tracks: no input {t}"));
        }
        let settings = StreamSettings {
            audio_tracks: 1 + tracks.len() as u8,
            ..settings_of(self.start_settings(sw), v)?
        };
        let gateway = self.new_gateway();
        // The program's sound, at the switcher's rate.
        gateway.set_rate(sw.rate());
        let id = gateway
            .add_with(dest, settings, true)
            .map_err(|e| e.to_string())?;
        let (split_s, split_mb) = (
            v["split_s"].as_u64().unwrap_or(0),
            v["split_mb"].as_u64().unwrap_or(0),
        );
        if split_s > 0 || split_mb > 0 {
            gateway.set_split(id, split_s, split_mb);
        }
        let g = gateway.clone();
        let sound = match sw.tap_sound_tracks(tracks, move |f| g.send(f)) {
            Ok(t) => t,
            Err(e) => {
                gateway.remove(id);
                return Err(e);
            }
        };
        // The program's pictures only: its sound comes with the tracks above. (From the GPU
        // where they are there, as the program's other recordings: taken from memory, each was
        // read back on the frame clock for this one.)
        let pictures = gateway.attach_pictures(sw.program_output());
        self.isos.lock_ok().insert(
            id,
            Iso {
                input: None,
                label: String::new(),
                mix: None,
                mix_name: None,
                gateway,
                dest: id,
                tap: IsoTaps::Tracks {
                    _pictures: pictures,
                    _sound: sound,
                },
            },
        );
        if let Some(n) = name_in(v) {
            self.names.lock_ok().insert(id, n.to_owned());
        }
        *self.version.lock_ok() += 1;
        Ok((id, json!({"id": id})))
    }

    /// One destination of the program (or of `v`'s `mix`), with its options and the
    /// optional auto-split of a recording. Returns its id.
    #[cfg(feature = "ffmpeg")]
    pub(super) fn add_one(
        &self,
        sw: &Switcher,
        dest: idn_ffmpeg::gateway::Destination,
        opts: idn_ffmpeg::gateway::AddOptions,
        v: &Value,
    ) -> Result<u64, String> {
        // A mix's output, streamed or recorded (§S.15): its own encoder.
        if let Some(mix) = v["mix"].as_u64() {
            let mix = u32::try_from(mix).map_err(|_| format!("no mix {mix}"))?;
            return self.add_mix_stream(sw, dest, opts, mix, v);
        }
        let settings = settings_of(self.start_settings(sw), v)?;
        let id = self
            .gateway
            .add_opts(dest, settings, opts)
            .map_err(|e| e.to_string())?;
        // Optional auto-split of a file recording into parts.
        let split_s = v["split_s"].as_u64().unwrap_or(0);
        let split_mb = v["split_mb"].as_u64().unwrap_or(0);
        if split_s > 0 || split_mb > 0 {
            self.gateway.set_split(id, split_s, split_mb);
        }
        Ok(id)
    }

    /// Streams or records a mix (§S.15) on its own encoder.
    #[cfg(feature = "ffmpeg")]
    pub(super) fn add_mix_stream(
        &self,
        sw: &Switcher,
        dest: idn_ffmpeg::gateway::Destination,
        opts: idn_ffmpeg::gateway::AddOptions,
        mix: u32,
        v: &Value,
    ) -> Result<u64, String> {
        // (Before its file or connection is opened.)
        if !sw.mix_names().iter().any(|(m, _)| *m == mix) {
            return Err(format!("no mix {mix}"));
        }
        let gateway = self.new_gateway();
        // A mix's sound is at the switcher's rate.
        gateway.set_rate(sw.rate());
        let settings = settings_of(self.start_settings(sw), v)?;
        let id = gateway
            .add_opts(dest, settings, opts)
            .map_err(|e| e.to_string())?;
        let (split_s, split_mb) = (
            v["split_s"].as_u64().unwrap_or(0),
            v["split_mb"].as_u64().unwrap_or(0),
        );
        if split_s > 0 || split_mb > 0 {
            gateway.set_split(id, split_s, split_mb);
        }
        let mix_name = mix_name_of(sw, mix);
        let g = gateway.clone();
        let tap = match sw.tap_mix(mix, move |f| g.send(f)) {
            Ok(t) => t,
            Err(e) => {
                gateway.remove(id);
                return Err(e);
            }
        };
        self.isos.lock_ok().insert(
            id,
            Iso {
                input: None,
                label: String::new(),
                mix: Some(mix),
                mix_name,
                gateway,
                dest: id,
                tap: IsoTaps::Mix { _tap: tap },
            },
        );
        Ok(id)
    }

    /// Mixes' streams and recordings whose mix is gone, fed again by the mix now of the
    /// same name (a setup loaded makes its mixes again under new ids): they stopped
    /// writing for good, with nothing said. One whose mix
    /// doesn't come back is shown by the health watch ("nothing to send").
    #[cfg(feature = "ffmpeg")]
    pub(super) fn reattach_mixes(&self, sw: &Switcher) {
        let mixes = sw.mix_names();
        let mut isos = self.isos.lock_ok();
        let mut changed = false;
        for iso in isos.values_mut() {
            let (Some(id), Some(name)) = (iso.mix, iso.mix_name.as_deref()) else {
                continue;
            };
            if mixes.iter().any(|(m, _)| *m == id) {
                continue;
            }
            let Some((new_id, _)) = mixes.iter().find(|(_, n)| n == name) else {
                continue;
            };
            let g = iso.gateway.clone();
            if let Ok(tap) = sw.tap_mix(*new_id, move |f| g.send(f)) {
                iso.tap = IsoTaps::Mix { _tap: tap };
                iso.mix = Some(*new_id);
                changed = true;
            }
        }
        drop(isos);
        if changed {
            *self.version.lock_ok() += 1;
        }
    }

    /// The address or file of the stream or recording `id`, if there is one.
    pub(super) fn target_of(&self, id: u64) -> Option<String> {
        #[cfg(feature = "ffmpeg")]
        {
            let mut all = self.statuses().into_iter();
            all.find(|(d, _, _)| d.id == id).map(|(d, _, _)| d.target)
        }
        #[cfg(not(feature = "ffmpeg"))]
        {
            let _ = id;
            None
        }
    }

    /// Pauses a recording (the program's or an ISO) or resumes it: one file, no gap.
    pub(super) fn pause(&self, id: u64, paused: bool) {
        #[cfg(feature = "ffmpeg")]
        {
            let iso = self
                .isos
                .lock_ok()
                .get(&id)
                .map(|i| (i.gateway.clone(), i.dest));
            match iso {
                Some((g, dest)) => g.set_paused(dest, paused),
                None => {
                    for g in self.gateways() {
                        g.set_paused(id, paused);
                    }
                }
            }
        }
        let _ = (id, paused);
        *self.version.lock_ok() += 1;
    }

    /// Records one input on its own (ISO), beside the program: its own encoder and file,
    /// a picture every program frame with the program's stamps (so it lines up in an
    /// editor), with its own sound. Optional `split_s`/`split_mb` as for `stream_add`.
    /// `made`: its file ([`file_for`](Self::file_for)).
    pub(super) fn iso_add(
        &self,
        sw: &Switcher,
        v: &Value,
        made: Option<NewFile>,
    ) -> Result<Value, String> {
        #[cfg(feature = "ffmpeg")]
        {
            use idn_ffmpeg::gateway::Destination;
            // (Before its file is made.)
            let (input, f, label) = iso_in(sw, v)?;
            // The file written (" (2)" after a name already taken; in the recordings
            // folder without one of its own; only in the allowed folders, §S.17a).
            let made = made.map_or_else(|| self.new_recording(f), Ok)?;
            let path = made.path().to_path_buf();
            let gateway = self.new_gateway();
            // (An input's own sound comes at the switcher's rate, and is placed by its
            // numbers only at the file's own.)
            gateway.set_rate(sw.rate());
            let mut settings = self.start_settings(sw);
            if self.settings.lock_ok().iso_gives_way {
                settings.file_buffer_mb = super::give_way::iso_buffer_mb(settings.file_buffer_mb);
            }
            let dest = gateway
                .add_with(
                    Destination::MadeFile(path, container_of(f)),
                    settings,
                    false,
                )
                .map_err(|e| e.to_string())?;
            let (split_s, split_mb) = (
                v["split_s"].as_u64().unwrap_or(0),
                v["split_mb"].as_u64().unwrap_or(0),
            );
            if split_s > 0 || split_mb > 0 {
                gateway.set_split(dest, split_s, split_mb);
            }
            let g = gateway.clone();
            let tap = match sw.tap_input(input, move |f| g.send(f)) {
                Ok(t) => IsoTaps::Input { tap: t },
                Err(e) => {
                    gateway.remove(dest);
                    return Err(e);
                }
            };
            self.isos.lock_ok().insert(
                dest,
                Iso {
                    input: Some(input),
                    label,
                    mix: None,
                    mix_name: None,
                    gateway,
                    dest,
                    tap,
                },
            );
            let mut reply = json!({"id": dest});
            self.keep_recording(dest, made, &mut reply);
            *self.version.lock_ok() += 1;
            Ok(reply)
        }
        #[cfg(not(feature = "ffmpeg"))]
        {
            let _ = (sw, v, made);
            Err("built without FFmpeg: no recordings".into())
        }
    }
}

/// A destination's state, as the API says it.
#[cfg(feature = "ffmpeg")]
fn state_name(s: &idn_ffmpeg::gateway::State) -> &'static str {
    use idn_ffmpeg::gateway::State;
    match s {
        State::Connecting => "connecting",
        State::Live => "live",
        State::Retrying(_) => "retrying",
        State::Failed(_) => "failed",
        State::Done => "done",
    }
}

/// The typed reason a stream in `state` with the error `err` doesn't run, `before` being the
/// one at the last look: while it connects again, that one stays. (Each look that fell in a
/// try forgot it, and the next one's refusal was an event again.)
#[cfg(feature = "ffmpeg")]
fn reason_now(err: &str, state: &str, before: Option<&'static str>) -> Option<&'static str> {
    super::problems::stream_reason(err).or(before.filter(|_| state == "connecting"))
}

/// How long the marks of the recordings closed are waited for.
#[cfg(feature = "ffmpeg")]
const MARKS_WAIT: Duration = Duration::from_secs(3);

/// How old a recording's disk space shown may be while its disk answers.
#[cfg(feature = "ffmpeg")]
const DISK_LOOK: Duration = Duration::from_secs(2);

#[cfg(feature = "ffmpeg")]
impl Streams {
    /// The settings a stream or recording starts from: the site's ([`site_settings`]), and
    /// whether recordings have an encoder of their own as set here.
    fn start_settings(&self, sw: &Switcher) -> idn_ffmpeg::gateway::StreamSettings {
        let mut st = site_settings(sw);
        if let Some(own) = self.settings.lock_ok().own_encoder {
            st.own_recording = own;
        }
        st
    }
}

/// The settings a stream or recording starts from: the defaults with what the site sets
/// for this machine as of now (`gateway.*`, §E.20), so a change is taken by the next
/// one started.
#[cfg(feature = "ffmpeg")]
fn site_settings(sw: &Switcher) -> idn_ffmpeg::gateway::StreamSettings {
    let mut st = idn_ffmpeg::gateway::StreamSettings::default();
    if let Some(site) = sw.site_options() {
        st.apply_site(&site);
    }
    st
}

/// A stream's or recording's own settings over the defaults: `size` ("1280x720"),
/// `codec` (h264, hevc, av1), `video_mbps`.
#[cfg(feature = "ffmpeg")]
fn settings_of(
    mut st: idn_ffmpeg::gateway::StreamSettings,
    v: &Value,
) -> Result<idn_ffmpeg::gateway::StreamSettings, String> {
    if let Some(size) = stream_size(v)? {
        st.size = Some(size);
    }
    if let Some(c) = v["codec"].as_str().filter(|s| !s.is_empty()) {
        st.codec =
            idn_open_protocol::codec::Codec::from_name(c).ok_or("codec: h264, hevc or av1")?;
    }
    if let Some(m) = v["video_mbps"].as_f64() {
        st.video_mbps = m.clamp(0.1, 200.0);
    }
    Ok(st)
}

/// What a stream's address may be.
#[cfg(feature = "ffmpeg")]
const URL_KINDS: &str = "url: rtmp://, rtmps:// or srt://";

/// The file `stream_add`'s `record` names, if any.
#[cfg(feature = "ffmpeg")]
fn record_in(v: &Value) -> Option<&str> {
    let record = v["record"].as_str().map(str::trim);
    record.filter(|r| !r.is_empty())
}

/// `iso_add`'s input, its file as given and the input's label.
#[cfg(feature = "ffmpeg")]
fn iso_in<'v>(sw: &Switcher, v: &'v Value) -> Result<(u32, &'v str, String), String> {
    // (Out of range is an error, not another input.)
    let input = u32::try_from(v["input"].as_u64().ok_or("input: an input id")?)
        .map_err(|_| "input: no such input")?;
    let file = v["file"].as_str().ok_or("file: a .mp4 or .mkv path")?;
    let label = sw.label_of(input).ok_or("input: no such input")?;
    Ok((input, file, label))
}

/// [`tracks_of`] the program's recording: a mix's has none.
#[cfg(feature = "ffmpeg")]
fn program_tracks(v: &Value) -> Result<Vec<u32>, String> {
    let tracks = tracks_of(v)?;
    if !tracks.is_empty() && !v["mix"].is_null() {
        return Err("tracks: for the program's recording, not a mix's".into());
    }
    Ok(tracks)
}

/// The input ids in `stream_add`'s `tracks` (none given: none).
#[cfg(feature = "ffmpeg")]
fn tracks_of(v: &Value) -> Result<Vec<u32>, String> {
    let id = |x: &Value| x.as_u64().and_then(|n| u32::try_from(n).ok());
    match &v["tracks"] {
        Value::Null => Some(Vec::new()),
        Value::Array(a) => a.iter().map(id).collect(),
        _ => None,
    }
    .ok_or_else(|| "tracks: a list of input ids".to_owned())
}

/// The `name` a body gives, if it isn't empty.
#[cfg(feature = "ffmpeg")]
fn name_in(v: &Value) -> Option<&str> {
    v["name"].as_str().map(str::trim).filter(|n| !n.is_empty())
}

/// A mix's name, if it has one.
#[cfg(feature = "ffmpeg")]
fn mix_name_of(sw: &Switcher, id: u32) -> Option<String> {
    sw.mix_names()
        .into_iter()
        .find(|(m, _)| *m == id)
        .map(|(_, name)| name)
        .filter(|n| !n.is_empty())
}

#[cfg(all(test, feature = "ffmpeg"))]
mod reason_tests {
    use super::reason_now;

    /// A refused stream that connects again is still refused, until it is live or fails
    /// otherwise.
    #[test]
    fn a_refusal_lasts_while_it_connects_again() {
        let refused = reason_now("HTTP 403 Forbidden", "retrying", None);
        assert!(refused.is_some());
        assert_eq!(reason_now("", "connecting", refused), refused);
        assert_eq!(reason_now("", "live", refused), None);
        assert_eq!(reason_now("timed out", "retrying", refused), None);
        assert_eq!(reason_now("", "connecting", None), None);
    }
}
