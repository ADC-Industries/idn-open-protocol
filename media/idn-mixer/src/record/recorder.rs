//! Recording: the [`Recorder`], its writer thread, and the recordings being made here.

use super::*;
use idn_sound::pass::Pass;

/// A recording's set-up beyond its tracks: its format, the desk's name and its settings.
#[derive(Debug, Clone, Default)]
pub struct Setup {
    pub format: Format,
    /// The desk's name, in `session.json`.
    pub desk: Option<String>,
    /// The desk's settings now, as a snapshot holds them: written as [`DESK`].
    pub settings: Option<Vec<u8>>,
    /// The most silence written for one gap, seconds (the desk's `record_gap_max_s`;
    /// `None`: [`RECORD_GAP_MAX_S`](crate::desk::RECORD_GAP_MAX_S)): a longer one ends the
    /// recording ([`Recorder::lost`]).
    pub gap_max_s: Option<u64>,
    /// How much sound can wait for the disk, seconds (the desk's `record_buffer_s`; `None`:
    /// [`RECORD_BUFFER_S`](crate::desk::RECORD_BUFFER_S)): what comes while that is full is
    /// dropped, counted, with silence in its place.
    pub buffer_s: Option<u64>,
    /// The most memory that sound may take, MB of 2^20 bytes (the desk's `record_buffer_mb`;
    /// `None`: [`RECORD_BUFFER_MB`](crate::desk::RECORD_BUFFER_MB)): with many tracks, or at
    /// a high rate, less than [`Setup::buffer_s`] can wait ([`Recorder::waits`] says how
    /// much).
    pub buffer_mb: Option<u64>,
    /// Other folders of recordings the new one's name must be free in too: a recording is
    /// asked for by its folder's name, whichever place it is in.
    pub others: Vec<PathBuf>,
    /// The folder's files are made by the writer as it starts, not by
    /// [`Recorder::start_with`]: that one answers once the folder is there, and what the desk
    /// plays from then on waits for its files ([`Setup::buffer_s`] of it at most, as with a
    /// disk that stalls later). Files that can't be made end the recording as an error while
    /// it runs does ([`Recorder::failure`]), and its stop takes the folder away.
    pub later: bool,
}

/// The longest a recording's folder name is made, bytes (as a rename takes it).
const FOLDER_MAX: usize = 200;
/// The longest a channel's name is in its track's file name, bytes (a file system takes
/// 255 for the whole name; its number, its part and its ending come to it).
const TRACK_MAX: usize = 100;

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
    /// Where the desk's clock puts its blocks.
    pub(super) intake: Arc<Intake>,
    pub(super) frames: Arc<AtomicU64>,
    /// The site time of the first sample, ns ([`NO_TIME`]: none, or not yet).
    pub(super) site_start: Arc<AtomicI64>,
    /// Its markers (§M.13).
    pub markers: Arc<markers::Store>,
    /// All the samples written as silence for lost ones.
    pub(super) filled: Arc<AtomicU64>,
    pub(super) error: Arc<Mutex<Option<Failure>>>,
    /// The writer ended (at an error): set before it lets go of the queues, its numbers and
    /// its files' headers put right.
    pub(super) ended: Arc<AtomicBool>,
    /// When it took its last sound: at the error or the gap that ended it, or its stop.
    pub(super) ended_at: Arc<OnceLock<Instant>>,
    /// Samples lost after the last block, for the writer to put as silence at the end.
    pub(super) tail: Arc<AtomicU64>,
    /// Moves with each thing the writer has done on the disk: a stop waits while it does.
    pub(super) beat: Arc<AtomicU64>,
    /// The longest a stop waits for a writer that does nothing ([`DISK_WAIT`]).
    pub(super) disk_wait: Duration,
    /// How much sound can wait for the disk.
    waits: Waits,
    /// Its files couldn't be made ([`Setup::later`]): nothing of it is kept.
    pub(super) unmade: Arc<AtomicBool>,
    /// The writer, giving back the tracks' peaks to be finished.
    pub(super) thread: Option<std::thread::JoinHandle<PeaksOut>>,
}

/// How much sound of a recording can wait for its disk, all its tracks together.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Waits {
    /// In blocks of the desk's.
    blocks: usize,
    pub seconds: f64,
    /// The memory that takes, MB of 2^20 bytes.
    pub mb: f64,
}

/// The least that can wait, blocks, whatever the settings say: the writer takes some at once.
const WAITS_LEAST: usize = 64;

impl Waits {
    /// The `setup`'s seconds of `tracks` at `rate`, in blocks of `block`, cut to its memory.
    pub(super) fn of(setup: &Setup, tracks: usize, rate: u32, block: usize) -> Waits {
        let seconds = setup.buffer_s.unwrap_or(crate::desk::RECORD_BUFFER_S);
        let mb = setup.buffer_mb.unwrap_or(crate::desk::RECORD_BUFFER_MB);
        let (rate, block) = (u64::from(rate.max(1)), block.max(1) as u64);
        let bytes = (block * 4 * tracks.max(1) as u64).max(1);
        let asked = seconds.saturating_mul(rate) / block;
        let fits = mb.saturating_mul(1 << 20) / bytes;
        let least = WAITS_LEAST as u64;
        let blocks = asked.min(fits).max(least);
        Waits {
            blocks: usize::try_from(blocks).unwrap_or(usize::MAX),
            // (As asked where it fits: whole blocks are a little less.)
            seconds: if blocks == asked {
                seconds as f64
            } else {
                blocks as f64 * block as f64 / rate as f64
            },
            mb: blocks as f64 * bytes as f64 / f64::from(1 << 20),
        }
    }

    /// Its seconds and its MB as they are shown.
    pub fn shown(&self) -> (f64, f64) {
        let tenths = |x: f64| (x * 10.0).round() / 10.0;
        (tenths(self.seconds), tenths(self.mb))
    }
}

/// A recording's end on the desk's clock ([`Recorder::intake`]), which puts each block here:
/// all it does is try, count and go on, whatever the writer, its disk or a status does.
pub struct Intake {
    /// Blocks on their way to the writer, and their buffers back from it to be filled
    /// again: no allocation per block on the desk's clock.
    pub(super) blocks: Pass<Queued>,
    pub(super) spare: Pass<Vec<Vec<f32>>>,
    /// Each track's desk input (from 0) and channel (from 1).
    tracks: Vec<(usize, usize)>,
    rate: u32,
    /// Frames handed to the writer (blocks dropped not counted): the sample the files are
    /// at once it has written them, where a marker placed now goes.
    queued: AtomicU64,
    site_start: Arc<AtomicI64>,
    /// (Shared: the count alone outlives a recording, without its buffers.)
    dropped: Arc<AtomicU64>,
    /// Samples lost since the last block queued (blocks dropped here, blocks the clock
    /// skipped): written as silence ahead of the next block, so what follows stays where
    /// it was played.
    owed: AtomicU64,
    /// `queued` and `owed` together, as one number for whoever asks where the recording is
    /// (read apart, a look between the two changes of one block stepped back).
    at: AtomicU64,
    /// The most samples owed for one gap, and whether one was longer: nothing more is
    /// taken, and the writer ends once it has written what is queued.
    gap_max: u64,
    over: Arc<AtomicBool>,
    /// The writer ended ([`Recorder`]'s).
    ended: Arc<AtomicBool>,
    /// A gap too long ended it, not said yet ([`Intake::tell_cut`]): its samples, and when
    /// on this machine's monotonic clock, ns.
    cut: AtomicBool,
    cut_gap: AtomicU64,
    cut_at: AtomicI64,
}

/// The longest a stop waits for a disk that takes nothing more: a slow one that goes on
/// is waited for as long as it does.
const DISK_WAIT: Duration = Duration::from_secs(20);
/// Each file's header is brought up to date, and the file synced, this often: a file at a
/// time, spread over it.
const SYNC_EVERY: Duration = Duration::from_secs(2);
/// How often the writer says the growing mark again (well within what makes one old:
/// [`idn_library::recording::STALE`]).
const MARK_EVERY: Duration = Duration::from_secs(15);

/// The growing mark of a recording under way, said again by its writer for as long as it
/// writes: one taken for left behind (the clock set forward, a disk that stood still) and
/// removed is there again, and not the rest of the recording counted as finished.
pub(super) struct Mark {
    dir: PathBuf,
    said: Instant,
    every: Duration,
}

impl Mark {
    /// The one in `dir`, just made; said again `every` so often.
    pub(super) fn new(dir: PathBuf, every: Duration) -> Mark {
        let said = Instant::now();
        Mark { dir, said, every }
    }

    /// Says it again when it is time to.
    fn keep(&mut self) {
        if self.said.elapsed() >= self.every {
            // (A disk full for now: said again the next time.)
            let _ = idn_library::recording::mark_growing(&self.dir);
            self.said = Instant::now();
        }
    }
}

/// Says that the writer ended, however it does: a panic is an error as any other (the
/// recording was shown as going on, with nothing written).
struct Ended {
    ended: Arc<AtomicBool>,
    at: Arc<OnceLock<Instant>>,
    error: Arc<Mutex<Option<Failure>>>,
}

impl Drop for Ended {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.error.lock_ok().get_or_insert_with(|| {
                Failure::new(Cause::Other, "its writer stopped at an internal error")
            });
        }
        let _ = self.at.set(Instant::now());
        self.ended.store(true, Ordering::Release);
    }
}

/// A recording's files as made: its tracks, their peaks, and what notes its first sample's
/// site time in `session.json`.
type Made = (TrackOuts, PeaksOut, Box<dyn FnOnce() + Send>);

/// A block for the writer, with the samples lost before it (silence in their place).
pub(super) struct Queued {
    pub(super) gap: u64,
    pub(super) block: Vec<Vec<f32>>,
}

/// No site time.
pub(super) const NO_TIME: i64 = i64::MIN;

/// A file's name from a channel's, of `max` bytes at most: letters, digits and
/// ` -_.()`, made one every system takes ([`idn_common::fsutil::to_safe_name`]); empty
/// when nothing is left.
pub(super) fn file_safe(s: &str, max: usize) -> String {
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
    idn_common::fsutil::to_safe_name(t.trim_matches([' ', '.']), max).unwrap_or_default()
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
    /// mark, the desk's settings, the track files. One that can't be started leaves no
    /// folder.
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
            .map(|n| file_safe(n, FOLDER_MAX))
            .filter(|n| !n.is_empty())
            .unwrap_or(stamp);
        let others = &setup.others;
        let dir = idn_common::fsutil::new_folder(root, &base, |n| {
            others.iter().any(|o| o.join(n).exists())
        })?;
        Recorder::start_in(dir.clone(), tracks, rate, block, setup).inspect_err(|_| {
            making(&dir, false);
            let _ = std::fs::remove_dir_all(&dir);
        })
    }

    /// [`Recorder::start_with`] in its folder `dir`, just made. (What an error leaves in it
    /// is the caller's to take away.)
    pub(super) fn start_in(
        dir: PathBuf,
        tracks: Vec<Track>,
        rate: u32,
        block: usize,
        setup: &Setup,
    ) -> io::Result<Recorder> {
        let files: Vec<String> = tracks
            .iter()
            .map(|t| format!("{:02} {}.wav", t.channel, file_safe(&t.name, TRACK_MAX)))
            .collect();
        let mut session = json!({
            "id": idn_open_protocol::random::token_hex(16),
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
        // The site time of its first sample into `session.json`, by the writer once that
        // sample is written (the desk's clock takes it, with the first block).
        let site_start = Arc::new(AtomicI64::new(NO_TIME));
        // The folder's files, in their order: made here, or by the writer as it starts
        // ([`Setup::later`]).
        let make = {
            let (dir, setup, site) = (dir.clone(), setup.clone(), site_start.clone());
            move || -> io::Result<Made> {
                idn_common::fsutil::write_atomic(
                    &dir.join(SESSION),
                    &serde_json::to_vec_pretty(&session).unwrap_or_default(),
                )?;
                // Growing from before its first track is made: the library leaves it alone.
                idn_library::recording::mark_growing(&dir)?;
                let (outs, peaks) = Recorder::make_files(&dir, &files, rate, &setup)?;
                let (path, mut session) = (dir.join(SESSION), session);
                let note_start: Box<dyn FnOnce() + Send> = Box::new(move || {
                    let ns = site.load(Ordering::Acquire);
                    if ns != NO_TIME {
                        session["start_site_ns"] = json!(ns);
                        let b = serde_json::to_vec_pretty(&session).unwrap_or_default();
                        let _ = idn_common::fsutil::write_atomic(&path, &b);
                    }
                });
                Ok((outs, peaks, note_start))
            }
        };
        making(&dir, true);
        let made = match setup.later {
            true => Err(make),
            false => Ok(make()?),
        };
        // So many blocks waiting at most, whatever their size (the disk stalling that long
        // drops blocks, counted, rather than holding up the desk).
        let waits = Waits::of(setup, tracks.len(), rate, block);
        let depth = waits.blocks;
        let spare = Pass::new(depth);
        // Blocks made here, ahead, as many as can wait: the clock thread only ever takes a
        // spare (made on it while none had come back yet, 64 against a queue of 1500; a bug
        // round).
        for _ in 0..depth {
            // (Each its own capacity: a cloned empty Vec keeps none.)
            let b = (0..tracks.len())
                .map(|_| Vec::with_capacity(block))
                .collect();
            let _ = spare.give(b);
        }
        let frames = Arc::new(AtomicU64::new(0));
        let error = Arc::new(Mutex::new(None));
        let ended = Arc::new(AtomicBool::new(false));
        let ended_at = Arc::new(OnceLock::new());
        let filled = Arc::new(AtomicU64::new(0));
        let over = Arc::new(AtomicBool::new(false));
        let intake = Arc::new(Intake {
            blocks: Pass::new(depth),
            spare,
            tracks: tracks.iter().map(|t| (t.input, t.channel)).collect(),
            rate,
            queued: AtomicU64::new(0),
            site_start: site_start.clone(),
            dropped: Arc::default(),
            owed: AtomicU64::new(0),
            at: AtomicU64::new(0),
            gap_max: setup
                .gap_max_s
                .unwrap_or(crate::desk::RECORD_GAP_MAX_S)
                .saturating_mul(u64::from(rate)),
            over: over.clone(),
            ended: ended.clone(),
            cut: AtomicBool::new(false),
            cut_gap: AtomicU64::new(0),
            cut_at: AtomicI64::new(0),
        });
        let from_clock = intake.clone();
        let (fr, er, en, format) = (frames.clone(), error.clone(), ended.clone(), setup.format);
        let (fi, at) = (filled.clone(), ended_at.clone());
        let (tail, beat) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
        let (ta, be) = (tail.clone(), beat.clone());
        let unmade = Arc::new(AtomicBool::new(false));
        let un = unmade.clone();
        let marked = dir.clone();
        let thread = std::thread::Builder::new()
            .name("idn-mixer-record".into())
            .spawn(move || {
                let _ended = Ended {
                    ended: en.clone(),
                    at: at.clone(),
                    error: er.clone(),
                };
                let made = made.or_else(|make| make());
                let (outs, mut peaks, note_start) = match made {
                    Ok(made) => made,
                    Err(e) => {
                        let why = format!("the recording's files couldn't be made: {e}");
                        *er.lock_ok() = Some(Failure::new(Cause::of(&e), why));
                        un.store(true, Ordering::Release);
                        return PeaksOut::new();
                    }
                };
                let files = Files {
                    outs,
                    peaks: &mut peaks,
                    rate,
                    format,
                    failing: None,
                };
                write_loop(
                    (&from_clock.blocks, &from_clock.spare),
                    files,
                    (&fr, &fi, &ta, &be),
                    &er,
                    (&en, &over, &at),
                    Some(note_start),
                    Mark::new(marked, MARK_EVERY),
                );
                from_clock.tell_cut(&mut er.lock_ok(), &at);
                peaks
            })?;
        Ok(Recorder {
            markers: Arc::new(markers::Store::new(dir.clone(), rate)),
            dir,
            tracks,
            started: Instant::now(),
            rate,
            format: setup.format,
            intake,
            frames,
            site_start,
            filled,
            error,
            ended,
            ended_at,
            tail,
            beat,
            disk_wait: DISK_WAIT,
            waits,
            unmade,
            thread: Some(thread),
        })
    }

    /// Its end on the desk's clock, which that thread keeps for as long as it records
    /// (nothing it does there waits for what is done with the recorder here).
    pub fn intake(&self) -> Arc<Intake> {
        self.intake.clone()
    }

    /// [`Intake::push`].
    pub fn push(&self, inputs: &[Vec<f32>]) {
        self.intake.push(inputs);
    }

    /// [`Intake::push_except`].
    pub fn push_except(&self, inputs: &[Vec<f32>], quiet: &[bool], due: Option<i64>) {
        self.intake.push_except(inputs, quiet, due);
    }

    /// [`Intake::lost`].
    pub fn lost(&self, frames: u64) {
        self.intake.lost(frames);
    }

    /// [`Intake::resumed`].
    pub fn resumed(&self, expected: i64, due: i64) {
        self.intake.resumed(expected, due);
    }

    /// [`Intake::position`].
    pub fn position(&self) -> u64 {
        self.intake.position()
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    /// The blocks dropped so far, their disk too slow for them: silence in their place.
    pub fn dropped_blocks(&self) -> u64 {
        self.intake.dropped.load(Ordering::Relaxed)
    }

    /// The count itself, which is final once the recording took its last block, and stays
    /// when the recorder is gone.
    pub fn dropped_count(&self) -> Arc<AtomicU64> {
        self.intake.dropped.clone()
    }

    /// How much sound can wait for its disk: [`Setup::buffer_s`], or what
    /// [`Setup::buffer_mb`] holds of it.
    pub fn waits(&self) -> Waits {
        self.waits
    }

    /// How far its writer is behind the desk's clock, seconds: the sound that waits for the
    /// disk, and what was lost behind it. 0 once it takes no more.
    pub fn lag_s(&self) -> f64 {
        if !self.writing() {
            return 0.0;
        }
        // (The written ones first: the other only grows meanwhile.)
        let frames = self.frames.load(Ordering::Relaxed);
        self.position().saturating_sub(frames) as f64 / f64::from(self.rate.max(1))
    }

    /// The site time of its first sample, ns (TAI since the PTP epoch): `None` when the
    /// desk had no site clock then, or before it has a sample.
    pub fn start_site_ns(&self) -> Option<i64> {
        let ns = self.site_start.load(Ordering::Acquire);
        (ns != NO_TIME).then_some(ns)
    }

    /// What went wrong with it, if anything did: what ended it before its stop (a file
    /// that couldn't be written, a gap too long: [`lost`](Self::lost)), or, while
    /// [`writing`](Self::writing), an error it goes on after (part of it may not be on the
    /// disk).
    pub fn error(&self) -> Option<String> {
        self.failure().map(|f| f.text)
    }

    /// [`error`](Self::error) with the word a program goes by.
    pub fn failure(&self) -> Option<Failure> {
        let mut error = self.error.lock_ok();
        self.intake.tell_cut(&mut error, &self.ended_at);
        error.clone()
    }

    /// Whether it still takes sound: not ended at an error, nor at a gap too long.
    pub fn writing(&self) -> bool {
        !self.ended.load(Ordering::Acquire) && !self.intake.over.load(Ordering::Acquire)
    }

    /// Where it is: its folder, length, size, blocks dropped, how far its writer is behind
    /// (`lag_s`) and any error. `seconds` and
    /// `bytes` are what its writer has given the files while it goes on (up to
    /// two seconds of it may be on its way to the disk); after an error, what every
    /// track's files hold. `running_s` ends with it.
    pub fn status(&self) -> Value {
        self.status_later()()
    }

    /// The status, made by what this gives when called: the caller lets go of the
    /// recorder first (the desk's clock takes it every block, and the list of markers,
    /// up to thousands, is copied and turned into JSON in the making).
    pub fn status_later(&self) -> impl FnOnce() -> Value + use<> {
        // (Before the numbers: those of one that ended are its last.)
        let ended = !self.writing();
        let failure = self.failure();
        let frames = self.frames.load(Ordering::Relaxed);
        let position = self.position();
        let dir = self.dir.clone();
        let rate = f64::from(self.rate);
        let until = self.ended_at.get().copied().unwrap_or_else(Instant::now);
        let running_s = until.saturating_duration_since(self.started).as_secs_f64();
        let bytes = frames * self.format.bytes() * self.tracks.len() as u64;
        let (format, tracks) = (self.format.name(), self.tracks.len());
        let (dropped, lag_s) = (self.dropped_blocks(), self.lag_s());
        let (buffer_s, buffer_mb) = self.waits.shown();
        let filled = self.filled.load(Ordering::Relaxed);
        let start_site_ns = self.start_site_ns();
        let markers = self.markers.clone();
        move || {
            json!({
                "folder": dir.file_name().map(|n| n.to_string_lossy().into_owned()),
                "path": dir.to_string_lossy(),
                "seconds": frames as f64 / rate,
                "position_s": position as f64 / rate,
                "running_s": running_s,
                "ended": ended,
                "bytes": bytes,
                "format": format,
                "tracks": tracks,
                "dropped_blocks": dropped,
                "lag_s": lag_s,
                "buffer_s": buffer_s,
                "buffer_mb": buffer_mb,
                "silence_s": filled as f64 / rate,
                "code": failure.as_ref().map(|f| f.code.as_str()),
                "error": failure.map(|f| f.text),
                "start_site_ns": start_site_ns,
                "markers": markers.markers(),
            })
        }
    }

    /// Finishes its files, its markers written into them: the status at the end.
    pub fn stop(self) -> Value {
        self.stop_with(None)
    }

    /// Finishes it, in this order: its tracks, their markers, their peaks, `desk_end` (the
    /// desk's settings now) as [`DESK_END`], and the growing mark let go last. The status
    /// at the end. A disk that takes nothing more is not waited for beyond a time: the
    /// status' `error` says so, and the recording stays marked as being made until the disk
    /// answers and its files are finished. `ended` says whether it had ended by itself
    /// before.
    pub fn stop_with(mut self, desk_end: Option<&[u8]>) -> Value {
        let by_itself = !self.writing();
        let peaks = self.finish();
        let mut st = self.status();
        st["ended"] = json!(by_itself);
        let Some(peaks) = peaks else {
            return st;
        };
        if self.unmake() {
            return st;
        }
        if let Err(e) = markers::finish(&self.markers, self.error().is_some()) {
            st["markers_error"] = json!(e.to_string());
            markers::owe(&self.dir);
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

    /// The writer ended, its files finished: the tracks' peaks it gives back. Samples lost
    /// since the last block queued go first, as silence after it (no block comes to carry
    /// them: the file ended short by them). `None`: its disk takes nothing more, and the
    /// writer was left to it (a stop waited for ever, and the desk's close with it).
    pub(super) fn finish(&mut self) -> Option<PeaksOut> {
        // (A gap that ended it is said first: it ended then, not now.)
        self.intake
            .tell_cut(&mut self.error.lock_ok(), &self.ended_at);
        let _ = self.ended_at.set(Instant::now());
        let gap = self.intake.owed.swap(0, Ordering::Relaxed);
        if gap > 0 && !self.ended.load(Ordering::Acquire) {
            self.tail.store(gap, Ordering::Release);
            self.intake.queued.fetch_add(gap, Ordering::Relaxed);
        }
        self.intake.note_place();
        // (The writer ends once it has written what is queued, then the tail.)
        self.intake.blocks.close();
        let Some(t) = self.thread.take() else {
            return Some(PeaksOut::new());
        };
        let (mut did, mut since) = (self.beat.load(Ordering::Relaxed), Instant::now());
        while !t.is_finished() {
            std::thread::sleep(Duration::from_millis(2));
            let now = self.beat.load(Ordering::Relaxed);
            if now != did {
                (did, since) = (now, Instant::now());
            } else if since.elapsed() >= self.disk_wait {
                self.leave(t);
                return None;
            }
        }
        Some(t.join().unwrap_or_default())
    }

    /// The writer `t` left with its disk: the files are finished, and the growing mark let
    /// go, once the disk answers. (Until then the recording is being made here: it is not
    /// moved, nor taken for one a dead desk left.)
    fn leave(&self, t: std::thread::JoinHandle<PeaksOut>) {
        let why = "the disk doesn't answer: the recording's last seconds aren't written; its \
                   files are finished once it does";
        {
            let mut error = self.error.lock_ok();
            let before = error.take();
            *error = Some(Failure::new(Cause::DiskGone, why).after(before));
        }
        let (dir, markers) = (self.dir.clone(), self.markers.clone());
        let unmade = self.unmade.clone();
        let name = "idn-mixer-record-end".to_owned();
        let _ = std::thread::Builder::new().name(name).spawn(move || {
            finish_peaks(t.join().unwrap_or_default());
            if unmade.load(Ordering::Acquire) {
                making(&dir, false);
                let _ = std::fs::remove_dir_all(&dir);
                return;
            }
            if markers::finish(&markers, true).is_err() {
                markers::owe(&dir);
            }
            let _ = let_go(&dir);
            idn_open_protocol::log::log(&format!(
                "mixer: recording: {}: its disk answers again; its files are finished",
                dir.display()
            ));
        });
    }

    /// Whether its files couldn't be made ([`Setup::later`]), its writer ended: its folder,
    /// which holds nothing of it, is taken away then.
    fn unmake(&self) -> bool {
        let unmade = self.unmade.load(Ordering::Acquire);
        if unmade {
            making(&self.dir, false);
            let _ = std::fs::remove_dir_all(&self.dir);
        }
        unmade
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

impl Intake {
    /// This block of the desk's inputs: the recorded ones' samples queued for the writer.
    pub fn push(&self, inputs: &[Vec<f32>]) {
        self.push_except(inputs, &[], None);
    }

    /// [`Intake::push`], silence written for the channels marked in `quiet` (by channel,
    /// from 0): those for the musicians' ears only (§M.32) never reach a recording.
    /// `due`: the moment the block was due on this machine's monotonic clock, its first
    /// sample's, which the recording's start is told by (`None`: a block just captured,
    /// whose last sample is now).
    pub fn push_except(&self, inputs: &[Vec<f32>], quiet: &[bool], due: Option<i64>) {
        // The writer gone (it stopped at an error): nothing more taken, filled or freed on
        // the clock (each block freed one of the spares it had given
        // back, until none was left). None spare: every block is waiting for the writer
        // (the queue full), so this one is dropped, counted, as a full queue drops it
        // (nothing made on the clock thread).
        if self.ended.load(Ordering::Acquire) || self.over.load(Ordering::Acquire) {
            return;
        }
        let n = inputs.first().map_or(0, Vec::len);
        let Some(mut block) = self.spare.take() else {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            self.lost(n as u64);
            return;
        };
        block.resize_with(self.tracks.len(), Vec::new);
        for (b, &(input, channel)) in block.iter_mut().zip(&self.tracks) {
            b.clear();
            match inputs.get(input) {
                Some(_) if quiet.get(channel.wrapping_sub(1)) == Some(&true) => {
                    b.resize(n, 0.0);
                }
                Some(v) => b.extend_from_slice(v),
                None => {}
            }
        }
        let n = block.first().map_or(0, Vec::len) as u64;
        if self.queued.load(Ordering::Relaxed) == 0 {
            // The first block: the site time of its first sample. A block of the desk's
            // clock is due when that clock reaches the block's first frame (the moment its
            // inputs are taken for and its outputs are stamped with), so `due` is that
            // moment as it is, nothing taken off. Without it the block is one captured up
            // to now: its first sample came a block ago.
            let clock = idn_open_protocol::node::clock::usable_mapping;
            let ns = match due {
                Some(mono) => clock().map(|m| m.site(mono)),
                None => idn_open_protocol::node::clock::site_now()
                    .map(|t| t - i128::from(n) * 1_000_000_000 / i128::from(self.rate.max(1))),
            }
            .map(|t| t.clamp(i128::from(i64::MIN) + 1, i128::from(i64::MAX)) as i64);
            self.site_start
                .store(ns.unwrap_or(NO_TIME), Ordering::Release);
        }
        let gap = self.owed.swap(0, Ordering::Relaxed);
        match self.blocks.give(Queued { gap, block }) {
            Ok(()) => {
                self.queued.fetch_add(gap + n, Ordering::Relaxed);
            }
            Err(Queued { block, .. }) => {
                // (Its buffer back, not freed here.)
                let _ = self.spare.give(block);
                self.dropped.fetch_add(1, Ordering::Relaxed);
                self.owed.fetch_add(gap, Ordering::Relaxed);
                self.lost(n);
            }
        }
        self.note_place();
    }

    /// Where the recording is, for its readers: what is queued and what is owed (silence
    /// that goes ahead of the next block).
    fn note_place(&self) {
        let at = self.queued.load(Ordering::Relaxed) + self.owed.load(Ordering::Relaxed);
        self.at.store(at, Ordering::Relaxed);
    }

    /// `frames` samples that never came (blocks the desk's clock skipped after a stall,
    /// a block dropped here): silence takes their place ahead of the next block, so the
    /// recording stays in time with pictures and with other recordings. Before its first
    /// block there is nothing to keep in time: the recording starts with that block.
    ///
    /// More than [`Setup::gap_max_s`] lost in one go (a machine that slept, where its
    /// monotonic clock counts the sleep; a disk that hung) ends the recording there, its
    /// error saying so: hours of silence on every track could fill the disk. What came
    /// before is kept, its files finished; [`Recorder::stop`] is still to be called.
    pub fn lost(&self, frames: u64) {
        if self.queued.load(Ordering::Relaxed) == 0 || self.over.load(Ordering::Acquire) {
            return;
        }
        let gap = self.owed.load(Ordering::Relaxed).saturating_add(frames);
        if gap <= self.gap_max {
            self.owed.store(gap, Ordering::Relaxed);
            self.note_place();
            return;
        }
        self.owed.store(0, Ordering::Relaxed);
        self.note_place();
        // (Said by whoever asks: words are made, and the error's lock taken, off the
        // clock. One the writer had ended before keeps its own error.)
        if !self.ended.load(Ordering::Acquire) {
            self.cut_gap.store(gap, Ordering::Relaxed);
            self.cut_at
                .store(idn_open_protocol::ptp::mono_ns(), Ordering::Relaxed);
            self.cut.store(true, Ordering::Release);
        }
        self.over.store(true, Ordering::Release);
    }

    /// The desk's clock runs again after it stopped on an error: its blocks go on at `due`,
    /// where the next one was due at `expected` (both on this machine's monotonic clock,
    /// ns). What went by between them is [`lost`](Self::lost).
    pub fn resumed(&self, expected: i64, due: i64) {
        let gap = u128::from(due.saturating_sub(expected).max(0).unsigned_abs());
        // (To the nearest sample.)
        let samples = (gap * u128::from(self.rate) + 500_000_000) / 1_000_000_000;
        if samples > 0 {
            self.lost(u64::try_from(samples).unwrap_or(u64::MAX));
        }
    }

    /// The sample the recording is at: the frames handed to its writer and those lost
    /// since (dropped with its queue full, skipped by the clock), which are written as
    /// silence ahead of the next block. A marker placed now goes here. (The queued ones
    /// alone stood still for as long as blocks were dropped: seconds behind a slow disk,
    /// and a marker set then was that much too early.)
    pub fn position(&self) -> u64 {
        self.at.load(Ordering::Relaxed)
    }

    /// A gap too long said once, where nobody waits: into `error`, with the one the writer
    /// went on after, and when into `ended_at`.
    fn tell_cut(&self, error: &mut Option<Failure>, ended_at: &OnceLock<Instant>) {
        if !self.cut.swap(false, Ordering::AcqRel) {
            return;
        }
        let rate = f64::from(self.rate.max(1));
        let why = format!(
            "ended at {:.1} s: {:.1} s of sound was lost in one go (the machine slept, or \
             the desk or its disk hung), more than the {} s of silence written for a gap \
             (record_gap_max_s)",
            self.position() as f64 / rate,
            self.cut_gap.load(Ordering::Relaxed) as f64 / rate,
            self.gap_max / u64::from(self.rate.max(1)),
        );
        let before = error.take();
        *error = Some(Failure::new(Cause::GapTooLong, why).after(before));
        let now = Instant::now();
        let ago = idn_open_protocol::ptp::mono_ns() - self.cut_at.load(Ordering::Relaxed);
        let at = now.checked_sub(Duration::from_nanos(ago.max(0).unsigned_abs()));
        let _ = ended_at.set(at.unwrap_or(now));
    }
}

impl Drop for Recorder {
    /// Not stopped (its desk gone): its tracks and peaks finished, the growing mark let go.
    fn drop(&mut self) {
        if self.thread.is_some()
            && let Some(peaks) = self.finish()
        {
            finish_peaks(peaks);
            if self.unmake() {
                return;
            }
            // (Ended at an error: its headers may say less than its files hold.)
            if self.error().is_some() {
                let _ = markers::finish(&self.markers, true);
            }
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
    /// The track whose WAV took no more ([`Files::write`]).
    pub(super) failing: Option<usize>,
}

impl Files<'_> {
    /// `gap` samples of silence on every track (`none`: some, to write it from); `false` as
    /// [`Files::write`]'s.
    fn silence(
        &mut self,
        gap: u64,
        none: &[f32],
        fail: &dyn Fn(io::Error),
        did: &dyn Fn(),
    ) -> bool {
        let mut left = gap;
        while left > 0 {
            let k = left.min(none.len() as u64) as usize;
            if !self.write(&|_| &none[..k], fail) {
                return false;
            }
            did();
            left -= k as u64;
        }
        true
    }

    /// One block (each track's samples from `of`) to the files and the peaks, a new part
    /// begun near 4 GB: `false` at the error that ends the recording (told to `fail`).
    fn write<'a>(&mut self, of: &dyn Fn(usize) -> &'a [f32], fail: &dyn Fn(io::Error)) -> bool {
        let (rate, format) = (self.rate, self.format);
        let tracks = self.outs.iter_mut().zip(self.peaks.iter_mut());
        for (i, ((path, w, part), pk)) in tracks.enumerate() {
            let samples = of(i);
            if w.data_bytes() + samples.len() as u64 * format.bytes() > PART_BYTES {
                if let Err(e) = w.sync() {
                    fail(e);
                }
                match wav_out(&part_path(path, *part + 1), rate, format) {
                    Ok(n) => {
                        *w = n;
                        *part += 1;
                    }
                    Err(e) => {
                        fail(e);
                        return false;
                    }
                }
            }
            if let Err(e) = w.write(samples) {
                self.failing = Some(i);
                fail(e);
                return false;
            }
            // (A peaks file that fails is dropped, never the recording.)
            if let Some((p, pw)) = pk
                && let Err(e) = pw.push(samples)
            {
                peaks_failed(p, &e);
                *pk = None;
            }
        }
        true
    }
}

/// How often the writer looks for its next block: nobody wakes it.
const QUEUE_LOOK: Duration = Duration::from_millis(5);

/// The next block in `queue`, waited for `within` this long (disconnected: closed, and all
/// of it taken).
fn next_queued(
    queue: &Pass<Queued>,
    within: Duration,
) -> Result<Queued, std::sync::mpsc::RecvTimeoutError> {
    use std::sync::mpsc::RecvTimeoutError;
    let until = Instant::now() + within;
    loop {
        if let Some(q) = queue.take() {
            return Ok(q);
        }
        if queue.over() {
            return Err(RecvTimeoutError::Disconnected);
        }
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(RecvTimeoutError::Timeout);
        }
        std::thread::sleep(left.min(QUEUE_LOOK));
    }
}

/// The writer: blocks to their files (and each track's peaks), each file's header brought
/// up to date and the file synced every 2 s, a new part near 4 GB; `first` once the first
/// block is written, the growing `mark` said again now and then. It ends when the recording
/// is stopped (then `tail`, the samples lost after the last block, as silence), at an error, and once `over` is set and the queue is
/// empty; then `ended` is set. `beat` moves with each thing done. After an error the files'
/// headers and `frames` are put right to what the files hold before that (a program that
/// ended with the recording not stopped left headers saying less, and the numbers counted
/// what never reached the disk).
///
/// The files are synced one at a time between the blocks, never for more than half of the
/// time: with all of them in a row, a disk slow to sync filled the queue of blocks behind
/// it, and sound was lost.
pub(super) fn write_loop(
    (queue, back): (&Pass<Queued>, &Pass<Vec<Vec<f32>>>),
    files: Files<'_>,
    (frames, filled, tail, beat): (&AtomicU64, &AtomicU64, &AtomicU64, &AtomicU64),
    error: &Mutex<Option<Failure>>,
    (ended, over, ended_at): (&AtomicBool, &AtomicBool, &OnceLock<Instant>),
    mut first: Option<Box<dyn FnOnce() + Send>>,
    mut mark: Mark,
) {
    let format = files.format;
    let mut files = files;
    let failed = std::cell::Cell::new(false);
    let fail = |e: io::Error| {
        failed.set(true);
        *error.lock_ok() = Some(Failure::from(&e));
    };
    let did = || {
        beat.fetch_add(1, Ordering::Relaxed);
    };
    let silence = [0f32; 4096];
    let mut stopped = false;
    // The next file to sync, when the last one was done, and the wait from then.
    let spread = SYNC_EVERY / u32::try_from(files.outs.len().max(1)).unwrap_or(u32::MAX);
    let (mut turn, mut synced, mut wait) = (0, Instant::now(), spread);
    loop {
        // (Read before the wait: nothing is queued once it is set, so a wait after that with
        // nothing in it means all is written.)
        let ending = over.load(Ordering::Acquire);
        let queued = match next_queued(queue, wait.min(Duration::from_millis(500))) {
            Ok(b) => Some(b),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) if ending => break,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        };
        if let Some(Queued { gap, mut block }) = queued {
            // (Taken before the desk's own guard, and of files played too: held as the desk
            // holds its inputs, here and not on its clock.)
            for t in &mut block {
                idn_common::pcm::clean(t);
            }
            // The samples lost before it, as silence on every track.
            stopped = !files.silence(gap, &silence, &fail, &did);
            let n = block.first().map_or(0, Vec::len) as u64;
            if !stopped {
                stopped = !files.write(&|i| block.get(i).map_or(&[], Vec::as_slice), &fail);
                did();
            }
            if stopped {
                break;
            }
            filled.fetch_add(gap, Ordering::Relaxed);
            frames.fetch_add(gap + n, Ordering::Relaxed);
            let _ = back.give(block);
            if let Some(f) = first.take() {
                f();
            }
        }
        mark.keep();
        if synced.elapsed() >= wait {
            let began = Instant::now();
            if let Some((_, w, _)) = files.outs.get_mut(turn) {
                if let Err(e) = w.sync() {
                    fail(e);
                }
                did();
            }
            turn = (turn + 1) % files.outs.len().max(1);
            synced = Instant::now();
            wait = spread.max(synced.saturating_duration_since(began));
        }
    }
    let gap = tail.load(Ordering::Acquire);
    if !stopped {
        stopped = !files.silence(gap, &silence, &fail, &did);
        if !stopped {
            filled.fetch_add(gap, Ordering::Relaxed);
            frames.fetch_add(gap, Ordering::Relaxed);
        }
    }
    if stopped {
        let _ = ended_at.set(Instant::now());
    }
    let Files { outs, failing, .. } = files;
    let mut written = Vec::with_capacity(outs.len());
    for (i, (path, mut w, part)) in outs.into_iter().enumerate() {
        // (The others' last sound still goes to the disk if it can: the recording is as
        // long as its shortest track.)
        let mut cut = failing == Some(i);
        if !cut && let Err(e) = w.sync() {
            // (What ended it stays said.)
            if !stopped {
                fail(e);
            }
            cut = true;
        }
        if cut {
            // (Where it can't be, a stop tries again.)
            let _ = w.cut();
        }
        did();
        written.push((path, part));
    }
    if failed.get()
        && let Some(n) = frames_held(&written, format)
    {
        frames.store(n, Ordering::Relaxed);
    }
    // (Before the queues go, with the function's end: the clock sees it first.)
    ended.store(true, Ordering::Release);
}

/// The frames every one of the tracks `written` has in its files (its first part and the
/// part it is on), by the files' lengths: no markers are in them yet. `None` when a file
/// can't be looked at.
fn frames_held(written: &[(PathBuf, u32)], format: Format) -> Option<u64> {
    let head = idn_common::wav::header(format.pcm(), 1, 48_000, 0).len() as u64;
    let held = |p: &Path| {
        let len = std::fs::metadata(p).ok()?.len();
        Some(len.saturating_sub(head) / format.bytes())
    };
    let mut least = None;
    for (path, parts) in written {
        let mut n = held(path)?;
        for k in 2..=*parts {
            n += held(&part_path(path, k))?;
        }
        least = Some(least.map_or(n, |l: u64| l.min(n)));
    }
    least
}
