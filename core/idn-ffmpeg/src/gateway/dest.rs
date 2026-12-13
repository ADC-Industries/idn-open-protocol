//! A destination: its packet queue, and the thread that connects, writes and reconnects.

use super::part::{Part, Sink, SplitAt, Took};
use super::*;

impl Dest {
    /// A destination with a new id (adaptive down to `adaptive` Mbit/s from `target`
    /// bit/s, sent from `via`).
    pub(super) fn new(
        dest: Destination,
        adaptive: Option<f64>,
        via: Option<IpAddr>,
        target: u64,
    ) -> Arc<Dest> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let d = Arc::new(Dest {
            id,
            target: dest,
            queue: Mutex::default(),
            ready: Condvar::new(),
            status: Mutex::new(DestinationStatus {
                id,
                target: String::new(),
                state: State::Connecting,
                bytes: 0,
                reconnects: 0,
                dropped: 0,
                skipped_pictures: 0,
                skipping: false,
                paused: false,
                adaptive: adaptive.is_some(),
                target_kbps: (target / 1000) as u32,
                video_kbps: (target / 1000) as u32,
                sent_kbps: 0,
                lag_ms: 0,
                via,
            }),
            stop: AtomicBool::new(false),
            need_key: AtomicBool::new(false),
            part: AtomicU64::new(0),
            split_s: AtomicU64::new(0),
            split_mb: AtomicU64::new(0),
            paused: AtomicBool::new(false),
            via,
            slow: AtomicBool::new(false),
            meter: Mutex::new((Instant::now(), 0, Instant::now())),
            adapt: adaptive
                .map(|floor| Mutex::new(Adapt::new(target, (floor * 1e6) as u64, Instant::now()))),
        });
        d.status.lock_ok().target = d.target.describe();
        d
    }

    /// Queues a packet; `true` if the destination was too slow and lost packets (it then
    /// needs a keyframe).
    pub(super) fn offer(&self, p: Arc<Pkt>) -> bool {
        // Ended: nothing reads its queue. Not connected: its queue is cleared when it
        // connects, so an overflow there isn't slowness and asks the shared encoder for no
        // keyframe (bug run 2026-12: a platform down for an hour forced one on the healthy
        // streams beside it every 3 s).
        let live = match self.status.lock_ok().state {
            State::Live => true,
            State::Done | State::Failed(_) => return false,
            State::Connecting | State::Retrying(_) => false,
        };
        let mut q = self.queue.lock_ok();
        // A stream more than a few seconds behind skips ahead: viewers stay near live (a
        // recording waits for its disk).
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
        q.push_back(p);
        self.ready.notify_one();
        overflowed && live
    }

    /// The URL to write: a recording whose encoder changed goes on in a new file
    /// (`name-2.mp4`), the one so far left complete, instead of being overwritten.
    pub(super) fn url(&self) -> String {
        let part = self.part.load(Ordering::Relaxed);
        match &self.target {
            Destination::File(path, _) if part > 0 => {
                let stem = path
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let ext = path
                    .extension()
                    .map(|e| format!(".{}", e.to_string_lossy()))
                    .unwrap_or_default();
                path.with_file_name(format!("{stem}-{}{ext}", part + 1))
                    .to_string_lossy()
                    .into_owned()
            }
            d => d.url(),
        }
    }

    pub(super) fn set(&self, s: State) {
        self.status.lock_ok().state = s;
    }

    /// Still waiting for its first parameters while the group's encoder won't open:
    /// shown as retrying with the reason (health "error"), not as connecting ("ok").
    /// `None`: it opened; back to connecting if it was shown so.
    pub(super) fn encoder_trouble(&self, why: Option<&str>) {
        let mut st = self.status.lock_ok();
        match (&st.state, why) {
            (State::Connecting, Some(w)) | (State::Retrying(_), Some(w))
                if st.reconnects == 0 =>
            {
                st.state = State::Retrying(format!("no encoder: {w}"));
            }
            (State::Retrying(m), None) if m.starts_with("no encoder: ") => {
                st.state = State::Connecting;
            }
            _ => {}
        }
    }

    /// Done or failed for good (its thread has ended).
    pub(super) fn ended(&self) -> bool {
        matches!(self.status.lock_ok().state, State::Done | State::Failed(_))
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
                self.target.describe(),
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
            log(&format!("gateway {}: the encoding ended", self.target.describe()));
            self.set(State::Failed("the encoding ended".into()));
        }
    }

    pub(super) fn write_loop(&self, g: &Group) {
        // Failed connections in a row: the wait before the next try (G4: back on air soon).
        let mut failures = 0usize;
        let mut first = true;
        // A recording split into parts: the keyframe that starts the next part and that
        // part (holding the sound written last), for the encoder version they are of.
        let mut split: Option<(u64, Arc<Pkt>, Part)> = None;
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
                self.set(State::Connecting);
            }
            first = false;
            // A recording takes every sound track; a stream (RTMP/SRT) the first only.
            let atb = (1, streams.audio_rate as i32);
            let n_extra = if self.target.is_file() {
                streams.extra_audio.len()
            } else {
                0
            };
            let mut specs = vec![
                StreamSpec {
                    params: &streams.video,
                    time_base: VIDEO_TB,
                },
                StreamSpec {
                    params: &streams.audio,
                    time_base: atb,
                },
            ];
            specs.extend(streams.extra_audio[..n_extra].iter().map(|p| StreamSpec {
                params: p,
                time_base: atb,
            }));
            let mut options = self.target.options(self.via);
            // An adaptive RTMP stream: about a second of it in the system's send buffer, at
            // least 1 MB (Linux lets it grow to several MB, seconds of a slow upload
            // unseen before the rate could follow).
            if let (Some(a), Destination::Rtmp(_)) = (&self.adapt, &self.target) {
                let bytes = (a.lock_ok().target / 8).max(1 << 20);
                options.push(("send_buffer_size", bytes.to_string()));
            }
            let options: Vec<(&str, &str)> =
                options.iter().map(|(k, v)| (*k, v.as_str())).collect();
            let mux = Muxer::open(
                self.target.format(),
                &self.url(),
                &specs,
                &options,
                Duration::from_secs(10),
            );
            let mut mux = match mux {
                Ok(m) => m,
                Err(e) => {
                    let msg = e.to_string();
                    log(&format!("gateway {}: {msg}", self.target.describe()));
                    if self.target.is_file() {
                        self.set(State::Failed(msg));
                        return;
                    }
                    self.set(State::Retrying(msg));
                    self.sleep(retry_after(failures));
                    failures += 1;
                    continue;
                }
            };
            let (mut part, mut next) = match carry {
                // The next part of a split recording starts on the keyframe that ended the
                // last one, the packets queued since kept.
                Some((_, key, part)) => (part, Some(key)),
                None => {
                    // Start on a keyframe, with times from zero (what piled up while it
                    // was away is not the connection's slowness).
                    self.queue.lock_ok().clear();
                    self.need_key.store(false, Ordering::Relaxed);
                    self.slow.store(false, Ordering::Relaxed);
                    g.keyframe.store(true, Ordering::Relaxed);
                    (Part::new(n_extra, streams.audio_rate), None)
                }
            };
            let r: io::Result<()> = loop {
                let p = match next.take() {
                    Some(p) => Some(p),
                    None => {
                        let mut q = self.queue.lock_ok();
                        if q.is_empty() {
                            // A poisoned lock waits on (consistency round 2026-12-02).
                            q = idn_common::sync::CondvarOk::wait_timeout_ok(
                                &self.ready,
                                q,
                                Duration::from_millis(200),
                            )
                            .0;
                        }
                        q.pop_front()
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
                let Some(p) = p else { continue };
                self.adapt(g, p.made.elapsed());
                // Paused: drop what comes; the part notes where its time stops.
                if self.paused.load(Ordering::Relaxed) {
                    part.pause();
                    continue;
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
                let mut out = Out {
                    mux: &mut mux,
                    dest: self,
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
            drop(mux); // the trailer: a recording is complete
            match r {
                Ok(()) if self.stopping(g) && split.is_none() => {
                    self.finish();
                    return;
                }
                Ok(()) => {}
                Err(e) => {
                    let msg = e.to_string();
                    log(&format!("gateway {}: {msg}", self.target.describe()));
                    if self.target.is_file() {
                        self.set(State::Failed(msg));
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
    mux: &'a mut Muxer,
    dest: &'a Dest,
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
        self.mux
            .write(stream, data, pts, length, tb, key, Duration::from_secs(10))?;
        self.dest.status.lock_ok().bytes += data.len() as u64;
        self.dest.metered();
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

    /// Only a connected destination's overflow asks the group for a keyframe and counts as
    /// dropped; an ended one queues nothing (bug run 2026-12).
    #[test]
    fn only_a_live_destinations_overflow_asks_for_a_keyframe() {
        let pkt = || {
            Arc::new(Pkt {
                made: Instant::now(),
                video: true,
                track: 0,
                data: Vec::new(),
                pts: 0,
                key: false,
            })
        };
        let file = Destination::File("/nowhere/x.mp4".into(), Container::Mp4);
        let d = Dest::new(file, None, None, 6_000_000);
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
