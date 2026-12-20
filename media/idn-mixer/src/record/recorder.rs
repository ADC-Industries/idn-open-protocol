//! Recording: the [`Recorder`], its writer thread, and the recordings being made here.

use super::*;

/// A recording's set-up beyond its tracks: its format, the desk's name and its settings.
#[derive(Debug, Clone, Default)]
pub struct Setup {
    pub format: Format,
    /// The desk's name, in `session.json`.
    pub desk: Option<String>,
    /// The desk's settings now, as a snapshot holds them: written as [`DESK`].
    pub settings: Option<Vec<u8>>,
}

/// Each track's peaks being written (`None`: none, or dropped at an error), with its file.
pub(super) type PeaksOut = Vec<Option<(PathBuf, peaks::PeaksWriter)>>;
/// Each track's WAV being written: its first part's path, the writer, the part it is on.
pub(super) type TrackOuts = Vec<(PathBuf, WavOut, u32)>;

/// The folders of the recordings this program is making now, each as given and as the
/// file system names it: a desk never follows one of its own (§M.36).
pub(super) static MAKING: Mutex<Vec<(PathBuf, PathBuf)>> = Mutex::new(Vec::new());

pub(super) fn canonical(dir: &Path) -> PathBuf {
    std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_owned())
}

/// The recording in `dir` is being made by this program (`on`: from its growing mark to
/// the mark let go), or no more.
pub(super) fn making(dir: &Path, on: bool) {
    let canon = canonical(dir);
    let mut m = MAKING.lock_ok();
    m.retain(|(d, c)| d != dir && *c != canon);
    if on {
        m.push((dir.to_owned(), canon));
    }
}

/// Whether a desk of this program is making the recording in `dir`.
pub fn made_here(dir: &Path) -> bool {
    let canon = canonical(dir);
    MAKING
        .lock_ok()
        .iter()
        .any(|(d, c)| d == dir || *c == canon)
}

/// The growing mark let go, and the recording made here no more.
pub(super) fn let_go(dir: &Path) -> io::Result<()> {
    let r = idn_library::recording::clear_growing(dir);
    making(dir, false);
    r
}

/// A track to record: a desk input, and the channel it is recorded for.
#[derive(Debug, Clone, PartialEq)]
pub struct Track {
    /// The desk input (from 0).
    pub input: usize,
    /// The channel (from 1) and its name, for the file's name and the session.
    pub channel: usize,
    pub name: String,
}

/// A recording under way; stopped (its files finished) when dropped or with
/// [`Recorder::stop`].
pub struct Recorder {
    pub dir: PathBuf,
    pub tracks: Vec<Track>,
    pub(super) started: Instant,
    pub(super) rate: u32,
    pub(super) format: Format,
    pub(super) tx: Option<SyncSender<Vec<Vec<f32>>>>,
    /// Blocks' buffers the writer is done with, filled again by [`push`](Self::push): no
    /// allocation per block on the desk's clock.
    pub(super) spare: Receiver<Vec<Vec<f32>>>,
    pub(super) frames: Arc<AtomicU64>,
    /// Frames handed to the writer (blocks dropped not counted): the sample the files are
    /// at once it has written them, where a marker placed now goes.
    pub(super) queued: AtomicU64,
    /// The site time of the first sample, ns ([`NO_TIME`]: none, or not yet).
    pub(super) site_start: Arc<AtomicI64>,
    /// Its markers (§M.13).
    pub markers: Arc<markers::Store>,
    pub(super) dropped: Arc<AtomicU64>,
    pub(super) error: Arc<Mutex<Option<String>>>,
    /// The writer ended (at an error): set before it lets go of the queues.
    pub(super) ended: Arc<AtomicBool>,
    /// The writer, giving back the tracks' peaks to be finished.
    pub(super) thread: Option<std::thread::JoinHandle<PeaksOut>>,
}

/// No site time.
pub(super) const NO_TIME: i64 = i64::MIN;

/// A file's name from a channel's: what a file system takes everywhere.
pub(super) fn file_safe(s: &str) -> String {
    let t: String = s
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || " -_.()".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    t.trim().trim_matches('.').to_owned()
}

impl Recorder {
    /// Starts recording `tracks` at `rate`, in blocks of `block` frames, into a new folder
    /// `name` (or the date and time) under `root`, as float with no desk settings.
    pub fn start(
        root: &Path,
        name: Option<&str>,
        tracks: Vec<Track>,
        rate: u32,
        block: usize,
    ) -> io::Result<Recorder> {
        Recorder::start_with(root, name, tracks, rate, block, &Setup::default())
    }

    /// [`Recorder::start`] as `setup` says. In this order: `session.json`, the growing
    /// mark, the desk's settings, the track files.
    pub fn start_with(
        root: &Path,
        name: Option<&str>,
        tracks: Vec<Track>,
        rate: u32,
        block: usize,
        setup: &Setup,
    ) -> io::Result<Recorder> {
        if tracks.is_empty() {
            return Err(idn_common::err::invalid_input("no channels to record"));
        }
        let stamp = idn_open_protocol::localtime::now().stamp();
        let base = name
            .map(file_safe)
            .filter(|n| !n.is_empty())
            .unwrap_or(stamp);
        let mut dir = root.join(&base);
        let mut k = 2;
        while dir.exists() {
            dir = root.join(format!("{base} ({k})"));
            k += 1;
        }
        std::fs::create_dir_all(&dir)?;
        let files: Vec<String> = tracks
            .iter()
            .map(|t| format!("{:02} {}.wav", t.channel, file_safe(&t.name)))
            .collect();
        let mut session = json!({
            "rate": rate,
            "format": setup.format.name(),
            "started": idn_open_protocol::localtime::now().stamp(),
            "start_site_ns": null,
            "tracks": tracks.iter().zip(&files).map(|(t, f)| json!({
                "channel": t.channel, "name": t.name, "input": t.input + 1, "file": f,
            })).collect::<Vec<_>>(),
        });
        if let Some(d) = &setup.desk {
            session["desk"] = json!(d);
        }
        idn_common::fsutil::write_atomic(
            &dir.join(SESSION),
            &serde_json::to_vec_pretty(&session).unwrap_or_default(),
        )?;
        // Growing from before its first track is made: the library leaves it alone.
        idn_library::recording::mark_growing(&dir)?;
        making(&dir, true);
        let made = Recorder::make_files(&dir, &files, rate, setup);
        let (outs, peaks) = match made {
            Ok(m) => m,
            Err(e) => {
                let _ = let_go(&dir);
                return Err(e);
            }
        };
        // The site time of its first sample into `session.json`, by the writer once that
        // sample is written (the desk's clock takes it, with the first block).
        let site_start = Arc::new(AtomicI64::new(NO_TIME));
        let note_start: Box<dyn FnOnce() + Send> = {
            let (site, path, mut session) = (site_start.clone(), dir.join(SESSION), session);
            Box::new(move || {
                let ns = site.load(Ordering::Acquire);
                if ns != NO_TIME {
                    session["start_site_ns"] = json!(ns);
                    let b = serde_json::to_vec_pretty(&session).unwrap_or_default();
                    let _ = idn_common::fsutil::write_atomic(&path, &b);
                }
            })
        };
        // 4 s of blocks waiting at most, whatever their size (the disk stalling that long
        // drops blocks, counted, rather than holding up the desk).
        let depth = (4 * rate as usize / block.max(1)).max(64);
        let (tx, rx) = sync_channel::<Vec<Vec<f32>>>(depth);
        let (back, spare) = sync_channel::<Vec<Vec<f32>>>(depth);
        // Blocks made here, ahead, as many as can wait: the clock thread only ever takes a
        // spare (made on it while none had come back yet, 64 against a queue of 1500; a bug
        // round).
        for _ in 0..depth {
            // (Each its own capacity: a cloned empty Vec keeps none.)
            let b = (0..tracks.len())
                .map(|_| Vec::with_capacity(block))
                .collect();
            let _ = back.try_send(b);
        }
        let frames = Arc::new(AtomicU64::new(0));
        let error = Arc::new(Mutex::new(None));
        let ended = Arc::new(AtomicBool::new(false));
        let (fr, er, en, format) = (frames.clone(), error.clone(), ended.clone(), setup.format);
        let thread = std::thread::Builder::new()
            .name("idn-mixer-record".into())
            .spawn(move || {
                let mut peaks = peaks;
                let files = Files {
                    outs,
                    peaks: &mut peaks,
                    rate,
                    format,
                };
                write_loop(rx, back, files, &fr, &er, &en, Some(note_start));
                peaks
            });
        let thread = match thread {
            Ok(t) => t,
            Err(e) => {
                let _ = let_go(&dir);
                return Err(e);
            }
        };
        Ok(Recorder {
            markers: Arc::new(markers::Store::new(dir.clone(), rate)),
            dir,
            tracks,
            started: Instant::now(),
            rate,
            format: setup.format,
            tx: Some(tx),
            spare,
            frames,
            queued: AtomicU64::new(0),
            site_start,
            dropped: Arc::new(AtomicU64::new(0)),
            error,
            ended,
            thread: Some(thread),
        })
    }

    /// This block of the desk's inputs: the recorded ones' samples queued for the writer.
    pub fn push(&self, inputs: &[Vec<f32>]) {
        self.push_except(inputs, &[]);
    }

    /// [`Recorder::push`], silence written for the channels marked in `quiet` (by channel,
    /// from 0): those for the musicians' ears only (§M.32) never reach a recording.
    pub fn push_except(&self, inputs: &[Vec<f32>], quiet: &[bool]) {
        let Some(tx) = &self.tx else { return };
        // The writer gone (it stopped at an error): nothing more taken, filled or freed on
        // the clock (each block freed one of the spares it had given
        // back, until none was left). None spare: every block is waiting for the writer
        // (the queue full), so this one is dropped, counted, as a full queue drops it
        // (nothing made on the clock thread).
        if self.ended.load(Ordering::Acquire) {
            return;
        }
        let mut block = match self.spare.try_recv() {
            Ok(b) => b,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => return,
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                return;
            }
        };
        block.resize_with(self.tracks.len(), Vec::new);
        let n = inputs.first().map_or(0, Vec::len);
        for (b, t) in block.iter_mut().zip(&self.tracks) {
            b.clear();
            match inputs.get(t.input) {
                Some(_) if quiet.get(t.channel.wrapping_sub(1)) == Some(&true) => {
                    b.resize(n, 0.0);
                }
                Some(v) => b.extend_from_slice(v),
                None => {}
            }
        }
        let n = block.first().map_or(0, Vec::len) as u64;
        if self.queued.load(Ordering::Relaxed) == 0 {
            // The first block: the site time of its first sample (now, less the block).
            let ns = idn_open_protocol::node::clock::site_now().map(|t| {
                let t = t - i128::from(n) * 1_000_000_000 / i128::from(self.rate.max(1));
                t.clamp(i128::from(i64::MIN) + 1, i128::from(i64::MAX)) as i64
            });
            self.site_start
                .store(ns.unwrap_or(NO_TIME), Ordering::Release);
        }
        match tx.try_send(block) {
            Ok(()) => {
                self.queued.fetch_add(n, Ordering::Relaxed);
            }
            Err(TrySendError::Full(_)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
            Err(TrySendError::Disconnected(_)) => {}
        }
    }

    /// The sample the recording is at: the frames handed to its writer (a marker placed
    /// now goes here).
    pub fn position(&self) -> u64 {
        self.queued.load(Ordering::Relaxed)
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    /// The site time of its first sample, ns (TAI since the PTP epoch): `None` when the
    /// desk had no site clock then, or before it has a sample.
    pub fn start_site_ns(&self) -> Option<i64> {
        let ns = self.site_start.load(Ordering::Acquire);
        (ns != NO_TIME).then_some(ns)
    }

    /// Where it is: its folder, length, size, blocks dropped and any error.
    pub fn status(&self) -> Value {
        let frames = self.frames.load(Ordering::Relaxed);
        json!({
            "folder": self.dir.file_name().map(|n| n.to_string_lossy().into_owned()),
            "path": self.dir.to_string_lossy(),
            "seconds": frames as f64 / self.rate as f64,
            "running_s": self.started.elapsed().as_secs_f64(),
            "bytes": frames * self.format.bytes() * self.tracks.len() as u64,
            "format": self.format.name(),
            "tracks": self.tracks.len(),
            "dropped_blocks": self.dropped.load(Ordering::Relaxed),
            "error": *self.error.lock_ok(),
            "start_site_ns": self.start_site_ns(),
            "markers": self.markers.markers(),
        })
    }

    /// Finishes its files, its markers written into them: the status at the end.
    pub fn stop(self) -> Value {
        self.stop_with(None)
    }

    /// Finishes it, in this order: its tracks, their markers, their peaks, `desk_end` (the
    /// desk's settings now) as [`DESK_END`], and the growing mark let go last. The status
    /// at the end.
    pub fn stop_with(mut self, desk_end: Option<&[u8]>) -> Value {
        let peaks = self.finish();
        let mut st = self.status();
        if let Err(e) = markers::finish(&self.markers) {
            st["markers_error"] = json!(e.to_string());
        }
        finish_peaks(peaks);
        if let Some(b) = desk_end
            && let Err(e) = idn_common::fsutil::write_atomic(&self.dir.join(DESK_END), b)
        {
            st["desk_error"] = json!(e.to_string());
        }
        if let Err(e) = let_go(&self.dir) {
            st["lock_error"] = json!(e.to_string());
        }
        st
    }

    /// The writer ended, its files finished: the tracks' peaks it gives back.
    pub(super) fn finish(&mut self) -> PeaksOut {
        self.tx = None;
        self.thread
            .take()
            .and_then(|t| t.join().ok())
            .unwrap_or_default()
    }

    /// Its folder made ready: each track's file and peaks.
    pub(super) fn make_files(
        dir: &Path,
        files: &[String],
        rate: u32,
        setup: &Setup,
    ) -> io::Result<(TrackOuts, PeaksOut)> {
        if let Some(b) = &setup.settings {
            idn_common::fsutil::write_atomic(&dir.join(DESK), b)?;
        }
        let mut outs = Vec::new();
        let mut pk = Vec::new();
        for f in files {
            let path = dir.join(f);
            outs.push((path.clone(), wav_out(&path, rate, setup.format)?, 1u32));
            // (No peaks is no reason not to record: `peaks_make` makes them after.)
            let p = peaks::path_for(&path);
            pk.push(match peaks::PeaksWriter::create(&p, rate) {
                Ok(w) => Some((p, w)),
                Err(e) => {
                    peaks_failed(&p, &e);
                    None
                }
            });
        }
        Ok((outs, pk))
    }
}

impl Drop for Recorder {
    /// Not stopped (its desk gone): its tracks and peaks finished, the growing mark let go.
    fn drop(&mut self) {
        if self.thread.is_some() {
            finish_peaks(self.finish());
            let _ = let_go(&self.dir);
        }
    }
}

/// A track's peaks given up: said once, the file taken away (`peaks_make` makes it later).
pub(super) fn peaks_failed(path: &Path, e: &io::Error) {
    idn_open_protocol::log::log(&format!(
        "mixer: recording: {}: no waveform data ({e})",
        path.display()
    ));
    let _ = std::fs::remove_file(path);
}

/// The tracks' peaks finished, their lengths in their headers.
pub(super) fn finish_peaks(peaks: PeaksOut) {
    for (p, w) in peaks.into_iter().flatten() {
        if let Err(e) = w.finish() {
            peaks_failed(&p, &e);
        }
    }
}

/// A recording's files as its writer has them: each track's WAV (its path, the part it
/// is on), each track's peaks, their rate and format.
pub(super) struct Files<'a> {
    pub(super) outs: TrackOuts,
    pub(super) peaks: &'a mut PeaksOut,
    pub(super) rate: u32,
    pub(super) format: Format,
}

/// The writer: blocks to their files (and each track's peaks), headers up to date every
/// 2 s, a new part near 4 GB; `first` once the first block is written.
pub(super) fn write_loop(
    rx: Receiver<Vec<Vec<f32>>>,
    back: SyncSender<Vec<Vec<f32>>>,
    files: Files<'_>,
    frames: &AtomicU64,
    error: &Mutex<Option<String>>,
    ended: &AtomicBool,
    mut first: Option<Box<dyn FnOnce() + Send>>,
) {
    let Files {
        mut outs,
        peaks,
        rate,
        format,
    } = files;
    let mut synced = Instant::now();
    let fail = |e: io::Error| *error.lock_ok() = Some(e.to_string());
    let mut stopped = false;
    loop {
        let block = match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(b) => Some(b),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        };
        if let Some(block) = block {
            let n = block.first().map_or(0, Vec::len) as u64;
            let tracks = outs.iter_mut().zip(&block).zip(peaks.iter_mut());
            for (((path, w, part), samples), pk) in tracks {
                if w.data_bytes() + samples.len() as u64 * format.bytes() > PART_BYTES {
                    if let Err(e) = w.sync() {
                        fail(e);
                    }
                    *part += 1;
                    let stem = path
                        .file_stem()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    let next = path.with_file_name(format!("{stem} part {part}.wav"));
                    match wav_out(&next, rate, format) {
                        Ok(n) => *w = n,
                        Err(e) => {
                            fail(e);
                            stopped = true;
                            break;
                        }
                    }
                }
                if let Err(e) = w.write(samples) {
                    fail(e);
                    stopped = true;
                    break;
                }
                // (A peaks file that fails is dropped, never the recording.)
                if let Some((p, pw)) = pk
                    && let Err(e) = pw.push(samples)
                {
                    peaks_failed(p, &e);
                    *pk = None;
                }
            }
            if stopped {
                // The recording ends at the first error (a full disk, a part that couldn't
                // be made): it went on with some tracks short and others whole, or past
                // a WAV's 4 GB, the tracks no longer lined up.
                for (_, w, _) in &mut outs {
                    let _ = w.sync();
                }
                break;
            }
            frames.fetch_add(n, Ordering::Relaxed);
            let _ = back.try_send(block);
            if let Some(f) = first.take() {
                f();
            }
        }
        if synced.elapsed() >= Duration::from_secs(2) {
            for (_, w, _) in &mut outs {
                if let Err(e) = w.sync() {
                    fail(e);
                }
            }
            synced = Instant::now();
        }
    }
    for (_, w, _) in &mut outs {
        if let Err(e) = w.sync() {
            fail(e);
        }
    }
    // (Before the queues go, with the function's end: the clock sees it first.)
    ended.store(true, Ordering::Release);
}
