//! A destination: its packet queue, and the thread that connects, writes and reconnects.

use super::part::{Part, Sink, SplitAt, Took};
use super::queue::{Put, Waiting};
use super::*;

impl Dest {
    /// A destination with a new id (adaptive down to `adaptive` Mbit/s from `target`
    /// bit/s, sent from `via`), a file written as `settings` say, its timecode counted from
    /// `starts`.
    pub(super) fn new(
        dest: Destination,
        adaptive: Option<f64>,
        via: Option<IpAddr>,
        target: u64,
        settings: &StreamSettings,
        starts: &StartClock,
    ) -> Arc<Dest> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let counting = dest.is_file().then(|| starts.counting());
        let d = Arc::new(Dest {
            id,
            target: dest,
            first: Mutex::default(),
            counting,
            queue: Mutex::default(),
            file_buffer: (settings.file_buffer_mb as usize).saturating_mul(1_000_000),
            file_finish: settings.file_finish,
            ready: Condvar::new(),
            status: Mutex::new(DestinationStatus {
                id,
                target: String::new(),
                state: State::Connecting,
                encode: 0,
                bytes: 0,
                reconnects: 0,
                dropped: 0,
                disk_cuts: 0,
                skipped_pictures: 0,
                skipping: false,
                sound_move_us: 0,
                sound_left_out: 0,
                sound_moved: 0,
                paused: false,
                adaptive: adaptive.is_some(),
                target_kbps: (target / 1000) as u32,
                video_kbps: (target / 1000) as u32,
                sent_kbps: 0,
                lag_ms: 0,
                via,
                start: None,
            }),
            stop: AtomicBool::new(false),
            need_key: AtomicBool::new(false),
            part: AtomicU64::new(0),
            split_s: AtomicU64::new(0),
            split_mb: AtomicU64::new(0),
            paused: AtomicBool::new(false),
            no_encoder: AtomicBool::new(false),
            via,
            slow: AtomicBool::new(false),
            meter: Mutex::new((Instant::now(), 0, Instant::now())),
            adapt: adaptive
                .map(|floor| Mutex::new(Adapt::new(target, (floor * 1e6) as u64, Instant::now()))),
        });
        d.status.lock_ok().target = d.target.describe();
        d
    }

    /// Told to stop: what is queued is written, then its file or connection is closed.
    pub(super) fn end(&self) {
        self.stop.store(true, Ordering::Relaxed);
        self.ready.notify_all();
    }

    /// Queues a packet; `true` if the destination needs a keyframe: it was too slow and lost
    /// packets (a stream), or goes on in a new file after that (a recording).
    pub(super) fn offer(&self, p: Arc<Pkt>) -> bool {
        // Ended: nothing reads its queue. Not connected: its queue is cleared when it
        // connects, so an overflow there isn't slowness and asks the shared encoder for no
        // keyframe (a platform down for an hour forced one on the healthy
        // streams beside it every 3 s).
        let live = match self.status.lock_ok().state {
            State::Live => true,
            State::Done | State::Failed(_) => return false,
            State::Connecting | State::Retrying(_) => false,
        };
        let mut q = self.queue.lock_ok();
        if self.target.is_file() && q.is_open() {
            return self.offer_file(q, p);
        }
        // A stream more than a few seconds behind skips ahead: viewers stay near live (a
        // recording waits for its disk, above).
        let behind = !self.target.is_file()
            && q.front()
                .is_some_and(|f| f.made.elapsed() > STREAM_MAX_WAIT);
        let overflowed = q.len() >= MAX_QUEUED || behind;
        if overflowed {
            // Too slow: start again from the next keyframe.
            let n = q.len() as u64;
            q.clear();
            if live {
                self.status.lock_ok().dropped += n;
                self.need_key.store(true, Ordering::Relaxed);
                self.slow.store(true, Ordering::Relaxed);
            }
        }
        q.push(p, false);
        self.ready.notify_one();
        overflowed && live
    }

    /// A packet for a recording's open file: it waits for the disk, up to the limit in
    /// memory ([`Queue::offer_file`]).
    fn offer_file(&self, mut q: std::sync::MutexGuard<'_, Queue>, p: Arc<Pkt>) -> bool {
        let put = q.offer_file(p, self.file_buffer);
        let waiting = q.bytes();
        drop(q);
        self.ready.notify_one();
        match put {
            Put::Queued => {}
            Put::Full => {
                // The cut counts here, not when the new file begins: a disk that never
                // catches up begins none.
                {
                    let mut st = self.status.lock_ok();
                    st.dropped += 1;
                    st.disk_cuts += 1;
                }
                log(&format!(
                    "gateway {}: the disk can't keep up, {:.0} MB waiting: this file ends with \
                     them, a new one begins once it caught up",
                    self.named(),
                    waiting as f64 / 1e6
                ));
            }
            Put::LeftOut => self.status.lock_ok().dropped += 1,
            Put::Resumed => return true,
        }
        false
    }

    /// How it is named in the log and its status: a recording by the file it writes.
    fn named(&self) -> String {
        self.status.lock_ok().target.clone()
    }

    /// The URL to write. A recording's file is a new one: its name is taken by making it, and
    /// one that is there already (an earlier recording's) is never written over: the first
    /// part gets the next free name (`name (2).mp4`, [`take_file`]). One whose encoder changed,
    /// or that is split, goes on in a new file beside it (`name-2.mp4`), the one so far left
    /// complete; a part gets the next number that is free. `taken`: the part's file once
    /// taken, opened again as long as the part is the same.
    fn url(&self, taken: &mut Option<(u64, PathBuf)>) -> io::Result<String> {
        let part = self.part.load(Ordering::Relaxed);
        if let Some((of, file)) = taken
            && *of == part
        {
            return Ok(file.to_string_lossy().into_owned());
        }
        let asked = match &self.target {
            Destination::File(path, _) | Destination::MadeFile(path, _) => path,
            d => return Ok(d.url()),
        };
        if part == 0 {
            let file = match &self.target {
                Destination::File(..) => take_file(asked)?,
                _ => asked.clone(),
            };
            let url = file.to_string_lossy().into_owned();
            if file != *asked {
                log(&format!(
                    "gateway {}: there is a file of that name already: recorded to {}",
                    self.named(),
                    redact(&url)
                ));
                self.status.lock_ok().target = redact(&url);
                *self.first.lock_ok() = Some(file.clone());
            }
            *taken = Some((part, file));
            return Ok(url);
        }
        // (Beside the first part's file, whatever name that got.)
        let first = self.first.lock_ok().clone();
        let path = first.as_ref().unwrap_or(asked);
        let stem = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let ext = path
            .extension()
            .map(|e| format!(".{}", e.to_string_lossy()))
            .unwrap_or_default();
        let mut part = part;
        loop {
            let file = path.with_file_name(format!("{stem}-{}{ext}", part + 1));
            let made = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&file);
            match made {
                Ok(_) => {
                    self.part.store(part, Ordering::Relaxed);
                    let url = file.to_string_lossy().into_owned();
                    *taken = Some((part, file));
                    return Ok(url);
                }
                // (A folder of that name: said as no access on some systems.)
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists || file.exists() => part += 1,
                Err(e) => {
                    return Err(io::Error::new(e.kind(), format!("{}: {e}", file.display())));
                }
            }
        }
    }

    pub(super) fn set(&self, s: State) {
        self.status.lock_ok().state = s;
    }

    /// Whether no video encoder of the group's works. Shown as retrying whatever its own
    /// state, live too (a recording got no pictures any more and still said it was fine);
    /// that state is shown again with the first picture.
    pub(super) fn set_no_encoder(&self, none: bool) {
        self.no_encoder.store(none, Ordering::Relaxed);
    }

    /// Done or failed for good (its thread has ended).
    pub(super) fn ended(&self) -> bool {
        matches!(self.status.lock_ok().state, State::Done | State::Failed(_))
    }

    /// Stopped, and all of it written.
    pub(super) fn done(&self) -> bool {
        self.status.lock_ok().state == State::Done
    }

    /// Failed for good: nothing more is written, and what waited is let go.
    fn failed(&self, why: String) {
        self.set(State::Failed(why));
        self.queue.lock_ok().clear();
    }

    /// How long opening it or a write to it may take.
    fn io_wait(&self) -> Duration {
        if self.target.is_file() {
            FILE_IO_WAIT
        } else {
            STREAM_IO_WAIT
        }
    }

    /// The end of a file or connection. A file is whole only once its end is written: an
    /// error there (a full disk, a share gone) is the recording's.
    fn close(&self, mux: Muxer) -> io::Result<()> {
        if !self.target.is_file() {
            return Ok(()); // (dropped: the trailer as far as the connection takes it)
        }
        mux.finish(self.file_finish)
            .map_err(|e| io::Error::new(e.kind(), format!("the file's end wasn't written: {e}")))
    }

    /// Its status, with the wait and the send rate as of now (a connection that hangs
    /// shows as one: its wait grows, its rate falls).
    pub(super) fn status(&self) -> DestinationStatus {
        let lag = self
            .queue
            .lock_ok()
            .front()
            .map_or(Duration::ZERO, |p| p.made.elapsed());
        let mut s = self.status.lock_ok().clone();
        s.lag_ms = lag.as_millis().min(u32::MAX as u128) as u32;
        if self.no_encoder.load(Ordering::Relaxed)
            && !matches!(s.state, State::Done | State::Failed(_))
        {
            s.state = State::Retrying(NO_ENCODER.into());
        }
        let (since, bytes, last_write) = *self.meter.lock_ok();
        let age = since.elapsed();
        s.sent_kbps = stale_rate(
            s.sent_kbps,
            s.bytes.saturating_sub(bytes),
            age,
            last_write.elapsed(),
        );
        s
    }

    /// Counts a write into the send meter (a new reading every two seconds).
    pub(super) fn metered(&self) {
        let mut m = self.meter.lock_ok();
        let age = m.0.elapsed();
        m.2 = Instant::now();
        if age >= Duration::from_secs(2) {
            let mut st = self.status.lock_ok();
            st.sent_kbps =
                (st.bytes.saturating_sub(m.1) as f64 * 8.0 / 1000.0 / age.as_secs_f64()) as u32;
            *m = (Instant::now(), st.bytes, m.2);
        }
    }

    /// An adaptive stream: the packet's wait (and drops) into its rate control; a new rate
    /// goes to the encoder.
    pub(super) fn adapt(&self, g: &Group, waited: Duration) {
        let Some(a) = &self.adapt else { return };
        let mut a = a.lock_ok();
        let now = Instant::now();
        let new = if self.slow.swap(false, Ordering::Relaxed) {
            a.overflow(now)
        } else {
            a.sample(waited, now)
        };
        if let Some(r) = new {
            g.bitrate.store(r, Ordering::Relaxed);
            self.status.lock_ok().video_kbps = (r / 1000) as u32;
            log(&format!(
                "gateway {}: video at {:.1} Mbit/s (asked {:.1})",
                self.named(),
                r as f64 / 1e6,
                a.target as f64 / 1e6
            ));
        }
    }

    /// Its own stop, or its group's: a group whose encode thread ended (a panic) sends
    /// nothing more, and was left out of `remove`'s search once pruned, so its
    /// destinations end by themselves (a recording kept its file open, with no trailer,
    /// for ever).
    fn stopping(&self, g: &Group) -> bool {
        self.stop.load(Ordering::Relaxed) || g.stop.load(Ordering::Relaxed)
    }

    /// Ended: done when stopped, failed when its group's encoding ended under it.
    fn finish(&self) {
        if self.stop.load(Ordering::Relaxed) {
            self.set(State::Done);
        } else {
            log(&format!("gateway {}: the encoding ended", self.named()));
            self.failed("the encoding ended".into());
        }
    }

    /// The sound tracks past the first it carries: a recording every one, a stream (RTMP/SRT)
    /// none.
    fn extra_tracks(&self, streams: &Streams) -> usize {
        if self.target.is_file() {
            streams.extra_audio.len()
        } else {
            0
        }
    }

    /// Its file or connection `url` opened for `streams`, with `tags` as its metadata.
    fn open_mux(
        &self,
        url: &str,
        streams: &Streams,
        tags: &[(&'static str, String)],
    ) -> io::Result<Muxer> {
        let atb = (1, streams.audio_rate as i32);
        let sound = |params| StreamSpec {
            params,
            time_base: atb,
            frame_rate: None,
        };
        let mut specs = vec![
            StreamSpec {
                params: &streams.video,
                time_base: VIDEO_TB,
                frame_rate: Some(streams.frame_rate)
                    .filter(|r| self.target.is_file() && r.0 > 0 && r.1 > 0),
            },
            sound(&streams.audio),
        ];
        let n_extra = self.extra_tracks(streams);
        specs.extend(streams.extra_audio[..n_extra].iter().map(sound));
        let mut options = self.target.options(self.via);
        // An adaptive RTMP stream: about a second of it in the system's send buffer, at
        // least 1 MB (Linux lets it grow to several MB, seconds of a slow upload
        // unseen before the rate could follow).
        if let (Some(a), Destination::Rtmp(_)) = (&self.adapt, &self.target) {
            let bytes = (a.lock_ok().target / 8).max(1 << 20);
            options.push(("send_buffer_size", bytes.to_string()));
        }
        let options: Vec<(&str, &str)> = options.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let tags: Vec<(String, String)> = tags
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.clone()))
            .collect();
        let about = crate::mux::About {
            tags: &tags,
            ..Default::default()
        };
        Muxer::open_described(
            self.target.format(),
            url,
            &specs,
            &options,
            self.io_wait(),
            &about,
        )
    }

    pub(super) fn write_loop(&self, g: &Group) {
        // Failed connections in a row: the wait before the next try (G4: back on air soon).
        let mut failures = 0usize;
        let mut first = true;
        // The file of the part being written.
        let mut taken = None;
        // A recording split into parts: the packet that starts the next part (a keyframe,
        // or the first one after a stall of the disk) and that part (holding the sound
        // written last), for the encoder version they are of.
        let mut split: Option<(u64, Arc<Pkt>, Part)> = None;
        let mut was_paused = false;
        loop {
            // (A recording split while it was being stopped writes what is queued into its
            // next part first.)
            if self.stopping(g) && split.is_none() {
                self.finish();
                return;
            }
            let Some(streams) = g.params.lock_ok().clone() else {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            };
            // A split goes on with the packets queued: nothing lost, not a reconnection.
            let carry = split.take().filter(|(v, _, _)| *v == streams.version);
            if carry.is_none() {
                if !first {
                    self.status.lock_ok().reconnects += 1;
                }
                self.queue.lock_ok().close();
                self.set(State::Connecting);
            }
            first = false;
            let n_extra = self.extra_tracks(&streams);
            // A connection is opened now, a file with its first picture: its header says when
            // that is.
            let mut out = Out {
                mux: None,
                dest: self,
                streams: &streams,
                taken: &mut taken,
            };
            if !self.target.is_file()
                && let Err(e) = out.open(None)
            {
                let msg = e.to_string();
                log(&format!("gateway {}: {msg}", self.named()));
                self.set(State::Retrying(msg));
                self.sleep(retry_after(failures));
                failures += 1;
                continue;
            }
            let (mut part, mut next) = match carry {
                // The next part of a split recording starts on the packet that ended the
                // last one, those queued since kept.
                Some((_, key, part)) => (part, Some(key)),
                None => {
                    // Start on a keyframe, with times from zero (what piled up while it
                    // was away is not the connection's slowness).
                    self.queue.lock_ok().start();
                    self.need_key.store(false, Ordering::Relaxed);
                    self.slow.store(false, Ordering::Relaxed);
                    g.keyframe.store(true, Ordering::Relaxed);
                    (Part::new(n_extra, streams.audio_rate), None)
                }
            };
            let r: io::Result<()> = loop {
                let p = match next.take() {
                    Some(pkt) => Some(Waiting {
                        pkt,
                        new_file: false,
                    }),
                    None => {
                        let mut q = self.queue.lock_ok();
                        if q.is_empty() {
                            // A poisoned lock waits on.
                            q = idn_common::sync::CondvarOk::wait_timeout_ok(
                                &self.ready,
                                q,
                                Duration::from_millis(200),
                            )
                            .0;
                        }
                        q.pop()
                    }
                };
                // Stopped and all queued written: the trailer next.
                if self.stopping(g) && p.is_none() {
                    break Ok(());
                }
                if g.params
                    .lock_ok()
                    .as_ref()
                    .is_some_and(|s| s.version != streams.version)
                {
                    // New encoder settings: a new header, and for a recording a new file.
                    if part.wrote() && self.target.is_file() {
                        self.part.fetch_add(1, Ordering::Relaxed);
                    }
                    break Ok(());
                }
                let Some(Waiting { pkt: p, new_file }) = p else {
                    continue;
                };
                self.adapt(g, p.made.elapsed());
                // Paused: drop what comes; the part notes where its time stops.
                // (The pictures of before the pause may still be in the encoder: they come
                // after the sound of their time, and are written.)
                let paused = self.paused.load(Ordering::Relaxed);
                if paused && !part.owes(&p) {
                    was_paused = true;
                    if !part.pictures_behind() {
                        part.pause();
                    }
                    continue;
                }
                if was_paused && !paused {
                    // Resumed before they had all come.
                    was_paused = false;
                    part.pause();
                }
                // The disk fell too far behind and packets were left out before this one:
                // this file ends here, whole, and the recording goes on in a new one (counted
                // when the first was left out, `offer_file`).
                if new_file && part.wrote() {
                    self.part.fetch_add(1, Ordering::Relaxed);
                    split = Some((streams.version, p, Part::new(n_extra, streams.audio_rate)));
                    break Ok(());
                }
                // After a drop, wait for the next keyframe (both streams: lip sync).
                if self.need_key.load(Ordering::Relaxed) {
                    if p.video && p.key {
                        self.need_key.store(false, Ordering::Relaxed);
                    } else {
                        continue;
                    }
                }
                let at = SplitAt {
                    s: self.split_s.load(Ordering::Relaxed),
                    mb: self.split_mb.load(Ordering::Relaxed),
                };
                match part.take(p, self.target.is_file(), at, g.expects_sound(), &mut out) {
                    Ok(Took::Done) => {}
                    Ok(Took::Started) => {
                        self.set(State::Live);
                        failures = 0;
                    }
                    Ok(Took::AskKey) => g.keyframe.store(true, Ordering::Relaxed),
                    Ok(Took::Split(key)) => {
                        // Past the split limit: this part ends here (its trailer next),
                        // the next one starts on this keyframe.
                        self.part.fetch_add(1, Ordering::Relaxed);
                        split = Some((streams.version, key, part.next()));
                        break Ok(());
                    }
                    Err(e) => break Err(e),
                }
            };
            // The trailer: a recording is complete, or it failed.
            let r = r.and_then(|()| {
                // Stopped before its first picture: an empty file, but one that opens.
                if out.mux.is_none() && self.stopping(g) && self.part.load(Ordering::Relaxed) == 0 {
                    out.open(None)?;
                }
                out.mux.take().map_or(Ok(()), |m| self.close(m))
            });
            match r {
                Ok(()) if self.stopping(g) && split.is_none() => {
                    self.finish();
                    return;
                }
                Ok(()) => {}
                Err(e) => {
                    let msg = e.to_string();
                    log(&format!("gateway {}: {msg}", self.named()));
                    if self.target.is_file() {
                        self.failed(msg);
                        return;
                    }
                    self.set(State::Retrying(msg));
                    self.sleep(retry_after(failures));
                    failures += 1;
                }
            }
        }
    }

    pub(super) fn sleep(&self, d: Duration) {
        let end = Instant::now() + d;
        while Instant::now() < end && !self.stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// A part's packets into the muxer, counted in the destination's status.
struct Out<'a> {
    /// The open file or connection.
    mux: Option<Muxer>,
    dest: &'a Dest,
    streams: &'a Streams,
    /// The file of the part being written ([`Dest::url`]).
    taken: &'a mut Option<(u64, PathBuf)>,
}

impl Out<'_> {
    /// Opens the file or connection, a file with what it says of its start.
    fn open(&mut self, start: Option<&FileStart>) -> io::Result<()> {
        let url = self.dest.url(self.taken)?;
        let mut tags = start.map_or(Vec::new(), |s| self.dest.target.tags(s));
        let mut opened = self.dest.open_mux(&url, self.streams, &tags);
        // A muxer that won't have the timecode: the recording is worth more.
        if let Err(e) = &opened
            && tags.iter().any(|t| t.0 == "timecode")
        {
            log(&format!(
                "gateway {}: {e}: opened again without its timecode",
                self.dest.named()
            ));
            tags.retain(|t| t.0 != "timecode");
            opened = self.dest.open_mux(&url, self.streams, &tags);
        }
        self.mux = Some(opened?);
        Ok(())
    }
}

impl Sink for Out<'_> {
    fn put(
        &mut self,
        stream: usize,
        data: &[u8],
        pts: i64,
        length: i64,
        tb: (i32, i32),
        key: bool,
    ) -> io::Result<()> {
        let mux = self.mux.as_mut();
        mux.ok_or_else(|| io::Error::other("written before it was opened"))?
            .write(stream, data, pts, length, tb, key, self.dest.io_wait())?;
        self.dest.status.lock_ok().bytes += data.len() as u64;
        self.dest.metered();
        Ok(())
    }

    fn start(&mut self, key: &Pkt) -> io::Result<()> {
        // (A connection is open by now, and so is a file that goes on after a pause.)
        if self.mux.is_some() {
            return Ok(());
        }
        let counting = self.dest.counting.as_ref();
        let start = counting.map(|c| c.start(key.stamp, self.streams.frame_rate));
        self.open(start.as_ref())?;
        let mut st = self.dest.status.lock_ok();
        if st.start.is_none() {
            st.start = start;
        }
        Ok(())
    }
}

/// The send rate to show when the meter's last reading is `age` old: nothing written for
/// 3 s is 0 (what was written before it stopped, spread over an ever longer time, never
/// reached 0, and "nothing to send" was never said: a lab check); else, with a reading
/// over 3 s old, `since_reading` bytes over that time; else the reading as it is.
fn stale_rate(reading_kbps: u32, since_reading: u64, age: Duration, idle: Duration) -> u32 {
    if idle >= Duration::from_secs(3) {
        0
    } else if age > Duration::from_secs(3) {
        (since_reading as f64 * 8.0 / 1000.0 / age.as_secs_f64()) as u32
    } else {
        reading_kbps
    }
}

#[cfg(test)]
mod offer_tests {
    use super::*;

    fn pkt() -> Arc<Pkt> {
        Arc::new(Pkt {
            made: Instant::now(),
            video: true,
            track: 0,
            data: vec![0; 1000],
            pts: 0,
            key: false,
            stamp: 0,
        })
    }

    /// A recording's packets wait for its disk however many they are (the sound of eight
    /// tracks is hundreds a second): only their size in memory has a limit. Past it some are
    /// left out and counted; once the disk caught up a keyframe is asked for, for the new
    /// file.
    #[test]
    fn a_recording_waits_for_its_disk_up_to_its_buffer() {
        let settings = StreamSettings {
            file_buffer_mb: 10,
            ..Default::default()
        };
        let d = testing::recording("/nowhere/x.mp4".into(), &settings);
        d.queue.lock_ok().start();
        d.set(State::Live);
        assert!((0..MAX_QUEUED * 10).all(|_| !d.offer(pkt())));
        assert_eq!(d.queue.lock_ok().len(), MAX_QUEUED * 10);
        assert_eq!((d.status().dropped, d.status().disk_cuts), (0, 0));
        assert!((0..10_000).all(|_| !d.offer(pkt())));
        let dropped = d.status().dropped;
        assert!(dropped > 0);
        assert!(d.queue.lock_ok().bytes() <= 10_000_000);
        // Written: the next packet is taken again.
        while d.queue.lock_ok().pop().is_some() {}
        assert!(d.offer(pkt()), "a keyframe asked for");
        assert!(!d.offer(pkt()));
        assert_eq!(d.status().dropped, dropped);
        assert!(d.queue.lock_ok().pop().unwrap().new_file);
    }

    /// A cut counts as soon as packets are left out, though the disk never catches up and no
    /// new file begins; once for each cut, not again as the new file begins.
    #[test]
    fn a_cut_counts_when_packets_begin_to_be_left_out() {
        let settings = StreamSettings {
            file_buffer_mb: 1,
            ..Default::default()
        };
        let d = testing::recording("/nowhere/x.mp4".into(), &settings);
        d.queue.lock_ok().start();
        d.set(State::Live);
        let left_out = || {
            let before = d.status().dropped;
            (0..100_000).any(|_| {
                d.offer(pkt());
                d.status().dropped > before
            })
        };
        assert_eq!(d.status().disk_cuts, 0);
        assert!(left_out());
        assert_eq!(d.status().disk_cuts, 1, "at the first one left out");
        assert!((0..100).all(|_| !d.offer(pkt())));
        assert_eq!(d.status().disk_cuts, 1, "the disk still behind");
        while d.queue.lock_ok().pop().is_some() {}
        assert!(d.offer(pkt()), "a new file");
        assert_eq!(d.status().disk_cuts, 1, "the same cut");
        assert!(left_out());
        assert_eq!(d.status().disk_cuts, 2);
    }

    /// Only a connected stream's overflow asks the group for a keyframe and counts as
    /// dropped; an ended one queues nothing.
    #[test]
    fn only_a_live_destinations_overflow_asks_for_a_keyframe() {
        let stream = Destination::Rtmp("rtmp://127.0.0.1/live/key".into());
        let d = Dest::new(
            stream,
            None,
            None,
            6_000_000,
            &StreamSettings::default(),
            &StartClock::default(),
        );
        // Connecting: what piles up is cleared quietly (cleared again when it connects).
        assert!((0..MAX_QUEUED * 2).all(|_| !d.offer(pkt())));
        assert_eq!(d.status().dropped, 0);
        d.set(State::Live);
        let asked = (0..MAX_QUEUED * 2).filter(|_| d.offer(pkt())).count();
        assert!(asked >= 1);
        assert!(d.status().dropped > 0);
        d.set(State::Failed("the disk is full".into()));
        d.queue.lock_ok().clear();
        assert!((0..MAX_QUEUED * 2).all(|_| !d.offer(pkt())));
        assert!(d.queue.lock_ok().is_empty());
    }
}

#[cfg(test)]
mod end_tests {
    use super::*;
    use crate::mux::AacEncoder;

    /// 2030-01-02T10:00:00.5Z, 100 ns.
    const STAMP: i64 = (1_893_542_400 + 36_000) * 10_000_000 + 5_000_000;

    fn pkt(video: bool) -> Arc<Pkt> {
        Arc::new(Pkt {
            made: Instant::now(),
            video,
            track: 0,
            data: vec![0; 64],
            pts: 0,
            key: true,
            stamp: STAMP,
        })
    }

    /// `d`'s writer on a thread, ready for packets. The pictures' stream is described as AAC
    /// too: the muxer only copies packets, and no video encoder is needed. `None` where this
    /// FFmpeg has no AAC encoder.
    fn writing(d: &Arc<Dest>) -> Option<(Arc<Group>, std::thread::JoinHandle<()>)> {
        let Ok(aac) = AacEncoder::open(48_000, 128, true) else {
            idn_common::testing::skip("ffmpeg", "no AAC encoder in this FFmpeg");
            return None;
        };
        let g = testing::group(vec![d.clone()]);
        *g.params.lock_ok() = Some(Arc::new(Streams {
            video: aac.parameters().unwrap(),
            audio: aac.parameters().unwrap(),
            extra_audio: Vec::new(),
            audio_rate: 48_000,
            frame_rate: (30, 1),
            version: 1,
        }));
        let (d2, g2) = (d.clone(), g.clone());
        let writer = std::thread::spawn(move || d2.write_loop(&g2));
        // The writer asks for a keyframe once its file is open.
        wait(|| g.keyframe.load(Ordering::Relaxed) || d.ended());
        Some((g, writer))
    }

    fn wait(until: impl Fn() -> bool) {
        let end = Instant::now() + Duration::from_secs(20);
        while !until() {
            assert!(Instant::now() < end, "never came");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn stop(d: &Dest, writer: std::thread::JoinHandle<()>) -> State {
        d.stop.store(true, Ordering::Relaxed);
        d.ready.notify_all();
        writer.join().unwrap();
        d.status().state
    }

    /// A recording the disk doesn't take is failed, not done. (`/dev/full` refuses every
    /// write, whichever part of the file reaches it first.)
    #[cfg(target_os = "linux")]
    #[test]
    fn a_file_the_disk_refuses_is_failed() {
        let d = testing::recording("/dev/full".into(), &StreamSettings::default());
        let Some((_g, writer)) = writing(&d) else {
            return;
        };
        d.offer(pkt(false));
        d.offer(pkt(true));
        wait(|| d.status().state == State::Live || d.ended());
        let state = stop(&d, writer);
        assert!(matches!(&state, State::Failed(_)), "{state:?}");
    }

    /// After packets were left out, the recording goes on in a new file, the first one
    /// whole. (The packets are put in the queue as they are after a cut: the cut itself is
    /// counted where they are left out, not here.)
    #[test]
    fn a_recording_goes_on_in_a_new_file_after_a_stall() {
        let dir = idn_common::testing::TempDir::new("gateway-disk-cut");
        let path = dir.join("service.mp4");
        let d = testing::recording(path.clone(), &StreamSettings::default());
        let Some((_g, writer)) = writing(&d) else {
            return;
        };
        {
            let mut q = d.queue.lock_ok();
            q.push(pkt(false), false);
            q.push(pkt(true), false);
            q.push(pkt(false), true);
            q.push(pkt(true), false);
        }
        d.ready.notify_all();
        wait(|| d.part.load(Ordering::Relaxed) == 1);
        assert_eq!(stop(&d, writer), State::Done);
        assert_eq!(d.status().disk_cuts, 0);
        for p in [path, dir.join("service-2.mp4")] {
            assert!(std::fs::metadata(&p).unwrap().len() > 0, "{}", p.display());
        }
        assert_eq!(d.status().bytes, 4 * 64);
    }

    /// A recording says when its first picture was, once that came, and so does its file.
    #[test]
    fn a_recording_says_when_it_starts() {
        let dir = idn_common::testing::TempDir::new("gateway-start");
        let path = dir.join("cam.mp4");
        let d = testing::recording(path.clone(), &StreamSettings::default());
        let Some((_g, writer)) = writing(&d) else {
            return;
        };
        assert_eq!(d.status().start, None);
        d.offer(pkt(false));
        d.offer(pkt(true));
        wait(|| d.status().start.is_some() || d.ended());
        let start = d.status().start.expect("started");
        assert_eq!(start.utc(3), "2030-01-02T10:00:00.500Z");
        assert!(start.timecode.ends_with(":00:15"), "{}", start.timecode);
        assert_eq!(stop(&d, writer), State::Done);
        // (The `date` tag; which atoms the muxer makes is its own business.)
        let file = std::fs::read(&path).unwrap();
        let said = b"2030-01-02T10:00:00.500Z";
        assert!(file.windows(said.len()).any(|w| w == said));
    }

    /// Stopped before its first picture: a file with nothing in it, but one that opens.
    #[test]
    fn a_recording_without_a_picture_is_an_empty_file() {
        let dir = idn_common::testing::TempDir::new("gateway-no-picture");
        let path = dir.join("cam.mp4");
        let d = testing::recording(path.clone(), &StreamSettings::default());
        let Some((_g, writer)) = writing(&d) else {
            return;
        };
        assert_eq!(stop(&d, writer), State::Done);
        assert!(std::fs::metadata(&path).unwrap().len() > 0);
        assert_eq!(d.status().start, None);
    }

    /// A file that has a part's name already (an earlier recording's) is left as it is: the
    /// part takes the next free number, and so does the one after it.
    #[test]
    fn a_part_is_never_written_over_an_older_file() {
        let dir = idn_common::testing::TempDir::new("gateway-part-names");
        let path = dir.join("service.mp4");
        let older = [dir.join("service-2.mp4"), dir.join("service-4.mp4")];
        for p in &older {
            std::fs::write(p, b"an earlier recording").unwrap();
        }
        let d = testing::recording(path.clone(), &StreamSettings::default());
        let Some((_g, writer)) = writing(&d) else {
            return;
        };
        {
            let mut q = d.queue.lock_ok();
            for new_file in [false, true, true] {
                q.push(pkt(false), new_file);
                q.push(pkt(true), false);
            }
        }
        d.ready.notify_all();
        // (The second cut's part: 3, then 4 as its first name is taken.)
        wait(|| d.part.load(Ordering::Relaxed) >= 3);
        assert_eq!(stop(&d, writer), State::Done);
        for p in &older {
            assert_eq!(std::fs::read(p).unwrap(), b"an earlier recording");
        }
        for p in [path, dir.join("service-3.mp4"), dir.join("service-5.mp4")] {
            assert!(std::fs::metadata(&p).unwrap().len() > 0, "{}", p.display());
        }
        assert_eq!(d.status().bytes, 6 * 64);
    }

    /// A recording's own name taken by an earlier one: that one keeps its bytes, the new one
    /// goes to the next free name, which the status says, its parts beside it. A file the
    /// caller made for it is written into.
    #[test]
    fn a_recording_is_never_written_over_an_older_file() {
        let dir = idn_common::testing::TempDir::new("gateway-name-taken");
        let path = dir.join("service.mp4");
        std::fs::write(&path, b"an earlier recording").unwrap();
        let d = testing::recording(path.clone(), &StreamSettings::default());
        let Some((_g, writer)) = writing(&d) else {
            return;
        };
        assert_eq!(d.status().target, path.to_string_lossy());
        {
            let mut q = d.queue.lock_ok();
            for new_file in [false, true] {
                q.push(pkt(false), new_file);
                q.push(pkt(true), false);
            }
        }
        d.ready.notify_all();
        let new = dir.join("service (2).mp4");
        // (The second part is begun: every packet was taken.)
        let second = dir.join("service (2)-2.mp4");
        wait(|| second.exists() && d.queue.lock_ok().is_empty());
        assert_eq!(stop(&d, writer), State::Done);
        assert_eq!(std::fs::read(&path).unwrap(), b"an earlier recording");
        assert_eq!(d.status().target, new.to_string_lossy());
        for p in [new, dir.join("service (2)-2.mp4")] {
            assert!(std::fs::metadata(&p).unwrap().len() > 0, "{}", p.display());
        }
        assert!(!dir.join("service-2.mp4").exists());
    }

    /// A file made for the recording by its caller is the one written, and no other.
    #[test]
    fn a_file_made_for_it_is_written_into() {
        let dir = idn_common::testing::TempDir::new("gateway-made-file");
        let path = take_file(&dir.join("service.mp4")).unwrap();
        let d = Dest::new(
            Destination::MadeFile(path.clone(), Container::Mp4),
            None,
            None,
            6_000_000,
            &StreamSettings::default(),
            &StartClock::default(),
        );
        assert_eq!(d.url(&mut None).unwrap(), path.to_string_lossy());
        assert_eq!(std::fs::read_dir(&*dir).unwrap().count(), 1);
        assert_eq!(d.status().target, path.to_string_lossy());
    }

    /// A part opened again (its encoder changed before anything was written) keeps the file
    /// it took.
    #[test]
    fn a_part_opened_again_keeps_its_file() {
        let dir = idn_common::testing::TempDir::new("gateway-part-again");
        let d = testing::recording(dir.join("service.mp4"), &StreamSettings::default());
        let mut taken = None;
        for _ in 0..2 {
            assert!(d.url(&mut taken).unwrap().ends_with("service.mp4"));
        }
        d.part.store(1, Ordering::Relaxed);
        for _ in 0..2 {
            assert!(d.url(&mut taken).unwrap().ends_with("service-2.mp4"));
        }
        d.part.store(2, Ordering::Relaxed);
        assert!(d.url(&mut taken).unwrap().ends_with("service-3.mp4"));
        // Its folder gone: said, never another place.
        let gone = testing::recording(dir.join("gone/x.mp4"), &StreamSettings::default());
        gone.part.store(1, Ordering::Relaxed);
        assert!(gone.url(&mut None).is_err());
    }
}

#[cfg(test)]
mod rate_tests {
    use super::*;

    #[test]
    fn a_destination_that_stopped_writing_shows_no_rate() {
        let s = Duration::from_secs;
        // Writing: the reading, or the bytes since it once it is old.
        assert_eq!(stale_rate(6000, 0, s(1), Duration::from_millis(20)), 6000);
        assert_eq!(
            stale_rate(6000, 3_000_000, s(4), Duration::from_millis(20)),
            6000
        );
        // Stopped: 0 from 3 s on, whatever was written before the stop.
        assert_eq!(stale_rate(6000, 400_000, s(2), s(2)), 6000);
        assert_eq!(stale_rate(6000, 400_000, s(5), s(3)), 0);
        assert_eq!(stale_rate(6000, 400_000, s(60), s(58)), 0);
    }
}
