//! Exports (§M.33): an offline desk runs a recording through its channels as fast as the
//! machine allows, with no clock, and writes what was asked for (the main mix, mix
//! buses, stems, the tracks themselves) into a folder of files. One at a time; more wait
//! their turn.
//!
//! While a pass runs it has the desk: the clock thread stands by ([`Renders::parks_clock`])
//! and the pass reads each block from the recording's files itself, so a slow disk or a
//! slow plugin makes the pass slower, never the export wrong (no block is ever silence
//! for want of time).

use super::{Console, Shared};
use crate::record::{Session, markers::MarkerList};
use crate::render::finish::{self, Chapter, Plan, RawWriter, Stream};
use crate::render::{Pos, Spec, What, plain_name, to_plain_name};
use idn_common::sync::LockOk as _;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Exports waiting, at most.
const QUEUE_MAX: usize = 32;
/// The longest a pass waits for a plugin's block (the clock waits a fraction of a block).
const PLUGIN_WAIT: Duration = Duration::from_secs(10);
/// Sound run through the desk before the range, seconds: its dynamics and tails are
/// where they would be had it played up to there.
const PRE_ROLL_S: u64 = 2;

/// An export asked for.
struct Job {
    id: u64,
    recording: String,
    dir: PathBuf,
    root: PathBuf,
    spec: Spec,
}

impl Job {
    fn json(&self) -> Value {
        json!({"id": self.id, "recording": self.recording,
            "what": self.spec.what.iter().map(|w| w.json()).collect::<Vec<_>>(),
            "format": self.spec.format.json()})
    }
}

#[derive(Default)]
struct Inner {
    queue: VecDeque<Job>,
    /// The one under way, as its state says it.
    running: Option<Value>,
    /// How the last one ended.
    last: Option<Value>,
    next_id: u64,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// A desk's exports: the one under way and those waiting.
#[derive(Default)]
pub(super) struct Renders {
    /// A pass has the desk; and the clock thread has seen so.
    hold: AtomicBool,
    parked: AtomicBool,
    /// The one under way is to stop; the desk is stopping (none starts).
    cancel: AtomicBool,
    stopping: AtomicBool,
    /// The one under way: how far (0 to 1000) and how fast (hundredths of real time).
    done: AtomicU32,
    speed: AtomicU32,
    inner: Mutex<Inner>,
}

impl Renders {
    /// For the clock thread, each block: whether a pass has the desk (the clock then runs
    /// no block).
    pub(super) fn parks_clock(&self) -> bool {
        let hold = self.hold.load(Ordering::Acquire);
        self.parked.store(hold, Ordering::Release);
        hold
    }

    /// The desk stops: the export under way given up, its thread ended.
    pub(super) fn stop(&self) {
        self.stopping.store(true, Ordering::Relaxed);
        self.cancel.store(true, Ordering::Relaxed);
        let t = {
            let mut g = self.inner.lock_ok();
            g.queue.clear();
            g.thread.take()
        };
        if let Some(t) = t {
            let _ = t.join();
        }
    }

    fn state(&self) -> Value {
        let g = self.inner.lock_ok();
        let running = g.running.clone().map(|mut r| {
            r["done"] = json!(f64::from(self.done.load(Ordering::Relaxed)) / 1000.0);
            r["speed"] = json!(f64::from(self.speed.load(Ordering::Relaxed)) / 100.0);
            r
        });
        json!({"running": running,
            "queued": g.queue.iter().map(Job::json).collect::<Vec<_>>(),
            "last": g.last})
    }
}

/// The desk held by a pass until dropped.
struct Hold<'a>(&'a Renders);

impl<'a> Hold<'a> {
    /// Takes the desk from the clock thread: once it has seen so (it looks every block).
    fn take(r: &'a Renders, stop: &AtomicBool) -> Result<Hold<'a>, String> {
        r.hold.store(true, Ordering::Release);
        let h = Hold(r);
        let end = Instant::now() + Duration::from_secs(5);
        while !r.parked.load(Ordering::Acquire) {
            if stop.load(Ordering::Relaxed) {
                return Err("cancelled".into());
            }
            if Instant::now() > end {
                return Err("the desk's clock did not stand by".into());
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        Ok(h)
    }
}

impl Drop for Hold<'_> {
    fn drop(&mut self) {
        self.0.hold.store(false, Ordering::Release);
    }
}

impl Console {
    /// Where exports go: the configured folder, else `exports` in the desk's state
    /// directory (without one, in the desk program's folder).
    pub fn exports_dir(&self) -> PathBuf {
        let c = &self.shared.cfg;
        c.exports.clone().unwrap_or_else(|| {
            c.state_dir
                .clone()
                .unwrap_or_else(|| idn_common::paths::program_dir("mixer"))
                .join("exports")
        })
    }

    /// Asks for an export (`render`'s fields: [`Spec::from_json`], and `recording`, the
    /// recording's folder name; without it, the one the soundcheck has loaded): `{"id"}`.
    /// It starts when those asked for before it are done; `render_done` or
    /// `render_failed` tells its end. On an offline desk only.
    pub fn render(&self, v: &Value) -> Result<Value, String> {
        let sh = &self.shared;
        if !sh.cfg.offline {
            return Err("exports are an offline desk's (start one on the recording)".into());
        }
        let spec = Spec::from_json(v)?;
        let recording = match v["recording"].as_str() {
            Some(n) => n.to_owned(),
            None => sh
                .soundcheck
                .lock_ok()
                .as_ref()
                .map(|s| s.name.clone())
                .ok_or("recording: which one (none is loaded)")?,
        };
        if !plain_name(&recording) || recording.starts_with('.') {
            return Err("recording: a recording's folder name".into());
        }
        // (Wherever it is: the library's recordings, or the desk's folder.)
        let dir = self.recording_dir(&recording)?;
        self.not_moving(&dir)?;
        // Every file there and readable now: an export never renders a missing part as
        // silence.
        let s = Session::open(&dir).map_err(|e| format!("{recording}: {e}"))?;
        if s.rate != sh.rate {
            return Err(format!(
                "{recording} is at {} Hz and this desk at {} Hz",
                s.rate, sh.rate
            ));
        }
        if spec.format.encoded() && ffmpeg().is_none() {
            return Err(
                "this format needs the ffmpeg program in IDN's programs folder (or on the PATH)"
                    .into(),
            );
        }
        let root = self.exports_dir();
        let mut g = sh.render.inner.lock_ok();
        if g.queue.len() >= QUEUE_MAX {
            return Err(format!("{QUEUE_MAX} exports are waiting already"));
        }
        g.next_id += 1;
        let id = g.next_id;
        g.queue.push_back(Job {
            id,
            recording,
            dir,
            root,
            spec,
        });
        if g.thread.as_ref().is_none_or(|t| t.is_finished()) {
            let sh = sh.clone();
            let t = std::thread::Builder::new()
                .name("idn-mixer-export".into())
                .spawn(move || work(&sh))
                .map_err(|e| e.to_string())?;
            g.thread = Some(t);
        }
        drop(g);
        self.bump();
        Ok(json!({"id": id}))
    }

    /// Gives up export `id` (waiting or under way); `None`: the one under way.
    pub fn render_cancel(&self, id: Option<u64>) -> Result<(), String> {
        let r = &self.shared.render;
        let mut g = r.inner.lock_ok();
        let running = g.running.as_ref().and_then(|v| v["id"].as_u64());
        if id.is_none_or(|i| Some(i) == running) {
            if running.is_none() {
                return Err("no export is under way".into());
            }
            r.cancel.store(true, Ordering::Relaxed);
            return Ok(());
        }
        let n = g.queue.len();
        g.queue.retain(|j| Some(j.id) != id);
        if g.queue.len() == n {
            return Err("no such export".into());
        }
        drop(g);
        self.bump();
        Ok(())
    }

    /// The exports: `{"running": {id, recording, what, format, done, speed} | null,
    /// "queued": [...], "last": {id, ok, …} | null}`; `done` 0 to 1, `speed` in times
    /// real time.
    pub fn render_state(&self) -> Value {
        self.shared.render.state()
    }
}

fn ffmpeg() -> Option<PathBuf> {
    idn_common::paths::find_program("ffmpeg", true)
}

/// The exports' thread: each waiting one in turn, until none waits.
fn work(sh: &Arc<Shared>) {
    let r = &sh.render;
    loop {
        let job = {
            let mut g = r.inner.lock_ok();
            if r.stopping.load(Ordering::Relaxed) {
                return;
            }
            let Some(job) = g.queue.pop_front() else {
                return;
            };
            g.running = Some(job.json());
            job
        };
        r.cancel.store(false, Ordering::Relaxed);
        r.done.store(0, Ordering::Relaxed);
        r.speed.store(0, Ordering::Relaxed);
        sh.version.bump();
        let result = pass(sh, &job);
        let last = match result {
            Ok(mut v) => {
                v["ok"] = json!(true);
                sh.events.emit(
                    "render_done",
                    "info",
                    &format!("Export of {:?} done", job.recording),
                    v.clone(),
                );
                v
            }
            Err(e) => {
                let mut v = job.json();
                v["ok"] = json!(false);
                v["error"] = json!(e);
                v["cancelled"] = json!(e == "cancelled");
                sh.events.emit(
                    "render_failed",
                    if e == "cancelled" { "info" } else { "error" },
                    &format!("Export of {:?}: {e}", job.recording),
                    v.clone(),
                );
                v
            }
        };
        let mut g = r.inner.lock_ok();
        g.running = None;
        g.last = Some(last);
        drop(g);
        sh.version.bump();
    }
}

/// Where a lane's sound comes from, each block.
#[derive(Clone, Copy)]
enum Src {
    /// Bus channels `j` and `j + 1`.
    Buses(usize),
    /// Channel `i` after its processing and fader.
    Stem(usize),
    /// Desk input `i` as the recording has it.
    Track(usize),
}

/// Where a lane's sound goes: straight into its file, or (a mix with a loudness target)
/// raw, to be measured first.
enum Out {
    Stream(Stream),
    Raw(RawWriter),
}

/// One file being made.
struct Lane {
    what: What,
    /// Its path in the export's folder.
    file: String,
    src: Src,
    out: Out,
}

/// Frames `skip..end` of a block's channel; of silence when the channel has none (a
/// channel at rest, a bus the desk doesn't have).
fn cut<'a>(s: Option<&'a [f32]>, silent: &'a [f32], skip: usize, end: usize) -> &'a [f32] {
    match s {
        Some(s) if s.len() >= end => &s[skip..end],
        _ => &silent[..end - skip],
    }
}

/// `HhMMmSSs` of `frames` at `rate`, for a folder's name.
fn name_time(frames: u64, rate: u32) -> String {
    let s = frames / u64::from(rate.max(1));
    format!("{}h{:02}m{:02}s", s / 3600, s / 60 % 60, s % 60)
}

/// A new folder `name` in `root` (` (2)`, ` (3)`… when taken).
fn fresh_dir(root: &Path, name: &str) -> Result<PathBuf, String> {
    std::fs::create_dir_all(root).map_err(|e| format!("{}: {e}", root.display()))?;
    for n in 1..1000 {
        let dir = root.join(if n == 1 {
            name.to_owned()
        } else {
            format!("{name} ({n})")
        });
        match std::fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(format!("{}: {e}", dir.display())),
        }
    }
    Err(format!("{name}: too many exports of that name"))
}

/// One export: the folder made and filled; what it holds. On an error the folder is
/// taken away again.
fn pass(sh: &Shared, job: &Job) -> Result<Value, String> {
    let spec = &job.spec;
    let mut session = Session::open(&job.dir).map_err(|e| format!("{}: {e}", job.recording))?;
    let rate = session.rate;
    let markers = MarkerList::load(&job.dir, rate)
        .map(|l| l.markers)
        .unwrap_or_default();
    let at = |p: Option<Pos>, or: u64| -> Result<u64, String> {
        Ok(match p {
            None => or,
            Some(Pos::Seconds(s)) => (s * f64::from(rate)).round() as u64,
            Some(Pos::Marker(id)) => markers
                .iter()
                .find(|m| u64::from(m.id) == id)
                .map(|m| m.at_samples)
                .ok_or_else(|| format!("no marker {id} in {}", job.recording))?,
        }
        .min(session.frames))
    };
    let (a, b) = (at(spec.from, 0)?, at(spec.to, session.frames)?);
    if a >= b {
        return Err("nothing in that range".into());
    }
    let frames = b - a;
    let chapters: Vec<Chapter> = if spec.chapters {
        markers
            .iter()
            .filter(|m| (a..b).contains(&m.at_samples))
            .map(|m| Chapter {
                at_s: (m.at_samples - a) as f64 / f64::from(rate),
                name: m.name.clone(),
            })
            .collect()
    } else {
        Vec::new()
    };
    let name = spec.name.clone().unwrap_or_else(|| {
        if (a, b) == (0, session.frames) {
            to_plain_name(&job.recording)
        } else {
            to_plain_name(&format!(
                "{} {}-{}",
                job.recording,
                name_time(a, rate),
                name_time(b, rate)
            ))
        }
    });
    let dir = fresh_dir(&job.root, &name)?;
    let r = fill(sh, job, &mut session, (a, b), &chapters, &dir).and_then(|files| {
        let v = json!({
            "id": job.id, "recording": job.recording, "folder": dir.to_string_lossy(),
            "name": dir.file_name().map(|n| n.to_string_lossy().into_owned()),
            "rate": rate,
            "from_s": a as f64 / f64::from(rate), "to_s": b as f64 / f64::from(rate),
            "seconds": frames as f64 / f64::from(rate),
            "format": spec.format.json(), "files": files,
            "chapters": chapters.iter().map(|c| json!({"at_s": c.at_s, "name": c.name}))
                .collect::<Vec<_>>(),
        });
        let about = dir.join("export.json");
        std::fs::write(&about, serde_json::to_vec_pretty(&v).unwrap_or_default())
            .map_err(|e| format!("{}: {e}", about.display()))?;
        Ok(v)
    });
    if r.is_err() {
        // (Made by this pass a moment ago: nothing of anyone else's is in it.)
        let _ = std::fs::remove_dir_all(&dir);
    }
    r
}

/// The files of one export made in `dir`: each as `{"what", "file", …}`.
fn fill(
    sh: &Shared,
    job: &Job,
    session: &mut Session,
    (a, b): (u64, u64),
    chapters: &[Chapter],
    dir: &Path,
) -> Result<Vec<Value>, String> {
    let spec = &job.spec;
    let r = &sh.render;
    let rate = session.rate;
    let frames = b - a;
    let ffmpeg = if spec.format.encoded() {
        ffmpeg()
    } else {
        None
    };
    let ext = spec.format.ext();
    let (bs, inputs, outputs, settings) = {
        let d = sh.desk.lock_ok();
        (d.block(), d.io().0, d.io().1, d.settings_arc())
    };
    let fed = session.inputs();
    // What each lane is: its file and where its sound comes from.
    let mut plan: Vec<(What, String, Src, usize)> = Vec::new();
    for &w in &spec.what {
        match w {
            What::Main => plan.push((w, format!("main.{ext}"), Src::Buses(0), 2)),
            What::Bus(n) => {
                if n > crate::desk::AUX {
                    return Err(format!("bus {n}: the desk has {}", crate::desk::AUX));
                }
                plan.push((w, format!("bus {n}.{ext}"), Src::Buses(2 * n), 2));
            }
            What::Stems => {
                for (i, c) in settings.channels.iter().enumerate() {
                    // The channels the recording feeds.
                    let input = c.source.unwrap_or(i + 1).wrapping_sub(1);
                    if !fed.contains(&input) {
                        continue;
                    }
                    let label = to_plain_name(&format!("{:02} {}", i + 1, c.name));
                    plan.push((w, format!("stems/{}.{ext}", label.trim()), Src::Stem(i), 1));
                }
            }
            What::Tracks => {
                for (&input, label) in fed.iter().zip(session.labels()) {
                    let label = label.split(" → ").next().unwrap_or("").to_owned();
                    let label = to_plain_name(&format!("{:02} {label}", input + 1));
                    plan.push((
                        w,
                        format!("tracks/{}.{ext}", label.trim()),
                        Src::Track(input),
                        1,
                    ));
                }
            }
        }
    }
    if plan.is_empty() {
        return Err("nothing to make: the recording feeds no channel of this desk".into());
    }
    for sub in ["stems", "tracks"] {
        if plan
            .iter()
            .any(|(_, f, ..)| f.starts_with(&format!("{sub}/")))
        {
            std::fs::create_dir_all(dir.join(sub)).map_err(|e| e.to_string())?;
        }
    }
    let mut lanes = Vec::with_capacity(plan.len());
    for (what, file, src, channels) in plan {
        let dst = dir.join(&file);
        // A mix to a loudness target is measured whole before it is written.
        let out = if what.is_mix() && spec.loudness.is_some() {
            let raw = dst.with_extension("raw.f32");
            Out::Raw(RawWriter::create(&raw, rate, channels).map_err(|e| e.to_string())?)
        } else {
            let j = finish::Job {
                plan: Plan::AS_IT_IS,
                // (The tracks are the recording as it is, cut.)
                fades: if what == What::Tracks {
                    Default::default()
                } else {
                    spec.fades
                },
                format: spec.format,
                tags: &spec.tags,
                chapters: if what.is_mix() { chapters } else { &[] },
                ffmpeg: ffmpeg.as_deref(),
            };
            Out::Stream(Stream::open(&dst, rate, channels, frames, &j)?)
        };
        lanes.push(Lane {
            what,
            file,
            src,
            out,
        });
    }
    // The desk's pass, the clock standing by.
    {
        let _hold = Hold::take(r, &r.cancel)?;
        let pre = a.min(PRE_ROLL_S * u64::from(rate));
        let mut pos = a - pre;
        session.seek(pos).map_err(|e| e.to_string())?;
        let mut planar = vec![vec![0f32; bs]; inputs];
        let mut out = vec![vec![0f32; bs]; outputs];
        let started = Instant::now();
        let silent = vec![0f32; bs];
        // Mix moves (§M.35): the desk set as they have it, block by block; its settings
        // given back when the pass ends.
        let mut moves = super::moves::ExportMoves::start(sh, &job.dir, pos);
        while pos < b {
            if r.cancel.load(Ordering::Relaxed) {
                return Err("cancelled".into());
            }
            if let Some(m) = &mut moves {
                m.before_block(pos);
            }
            for p in &mut planar {
                p.fill(0.0);
            }
            let block = session.read(bs, inputs).map_err(|e| e.to_string())?;
            for (i, v) in block.into_iter().flatten() {
                if let Some(p) = planar.get_mut(i) {
                    let k = p.len().min(v.len());
                    p[..k].copy_from_slice(&v[..k]);
                }
            }
            // The plugins' block waited for as long as it takes, the desk let go.
            let ask = sh.desk.lock_ok().plugin_ask();
            let fetched = ask.map(|a| a.patient(PLUGIN_WAIT).wait());
            let mut d = sh.desk.lock_ok();
            let fetched = fetched.map(|(f, host)| {
                d.give_back(host);
                f
            });
            d.process_fetched(&planar, &mut out, fetched);
            // The part of this block in the range.
            let skip = a.saturating_sub(pos).min(bs as u64) as usize;
            let end = (b - pos).min(bs as u64) as usize;
            if end > skip {
                let n = end - skip;
                for l in &mut lanes {
                    let cut = |s| cut(s, &silent, skip, end);
                    let (one, two);
                    let ch: &[&[f32]] = match l.src {
                        Src::Buses(j) => {
                            two = [cut(d.export_bus(j)), cut(d.export_bus(j + 1))];
                            &two
                        }
                        Src::Stem(i) => {
                            one = [cut(d.export_stem(i))];
                            &one
                        }
                        Src::Track(i) => {
                            one = [cut(planar.get(i).map(Vec::as_slice))];
                            &one
                        }
                    };
                    match &mut l.out {
                        Out::Stream(s) => s.write(ch, n)?,
                        Out::Raw(w) => w.write(ch, n).map_err(|e| e.to_string())?,
                    }
                }
            }
            drop(d);
            pos += bs as u64;
            // The pass is the first nine tenths; the finishing the rest.
            let part = (pos.saturating_sub(a)) as f64 / frames as f64;
            r.done
                .store((part.min(1.0) * 900.0) as u32, Ordering::Relaxed);
            let took = started.elapsed().as_secs_f64().max(1e-3);
            let played = (pos - (a - pre)) as f64 / f64::from(rate);
            r.speed
                .store((played / took * 100.0) as u32, Ordering::Relaxed);
        }
    }
    // The files finished: those written as they came closed, the measured mixes made.
    let count = lanes.len().max(1) as f32;
    let mut files = Vec::with_capacity(lanes.len());
    for (k, l) in lanes.into_iter().enumerate() {
        let mut about = json!({"what": l.what.json(), "file": l.file});
        match l.out {
            Out::Stream(s) => s.close()?,
            Out::Raw(w) => {
                let raw = w.done().map_err(|e| e.to_string())?;
                let made = (|| {
                    let m = finish::measure(&raw, &r.cancel).map_err(|e| match e.kind() {
                        std::io::ErrorKind::Interrupted => "cancelled".to_owned(),
                        _ => e.to_string(),
                    })?;
                    let plan = match spec.loudness {
                        Some(t) => {
                            // (The loudness as asked; the peak with the coder's room.)
                            let t = crate::render::Target {
                                true_peak: t.true_peak - spec.format.coder_room_db(),
                                ..t
                            };
                            finish::fit(&raw, Plan::of(m, t), t, spec.fades, &r.cancel)?
                        }
                        None => Plan::AS_IT_IS,
                    };
                    let j = finish::Job {
                        plan,
                        fades: spec.fades,
                        format: spec.format,
                        tags: &spec.tags,
                        chapters,
                        ffmpeg: ffmpeg.as_deref(),
                    };
                    finish::finish(&raw, &dir.join(&l.file), &j, &r.cancel, &|p| {
                        let done = 900.0 + 100.0 * (k as f32 + p) / count;
                        r.done.store(done as u32, Ordering::Relaxed);
                    })?;
                    Ok::<_, String>((m, plan))
                })();
                let _ = std::fs::remove_file(&raw.path);
                let (m, plan) = made?;
                about["measured_lufs"] = json!(m.lufs);
                about["measured_true_peak"] = json!(m.true_peak);
                about["gain_db"] = json!(plan.gain_db);
                about["limited"] = json!(plan.ceiling_db.is_some());
            }
        }
        files.push(about);
    }
    r.done.store(1000, Ordering::Relaxed);
    Ok(files)
}

#[cfg(test)]
mod tests;
