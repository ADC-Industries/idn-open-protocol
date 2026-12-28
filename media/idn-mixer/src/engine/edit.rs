//! Clip editing (§M.37): an offline desk's edit list of the loaded recording, with its
//! history ([`crate::record::edit`]), as commands, the state's `edit` and events. A list
//! is kept locally (in the desk's folder of local versions for the recording, on this
//! machine only) or with the recording (its folder), as mix versions are (§M.36); a
//! name kept in both places is the local one. A new list is made only where `edit_open`
//! gives `store`: opening a name the recording hasn't is refused. Each step, undo
//! and redo that changed a list is `edit_changed {edit, rev, changed, removed, added,
//! markers, description, by}` on the push channel; a list opened or closed is
//! `edit_opened {name, made?}`; one moved between the two places is `edit_stored
//! {recording, name, store}`. A list open is held by its desk ([`Hold`]): a second desk
//! of the machine is refused it. Each change that moved sound along the timeline moves
//! the lines of the mix versions made on the list's timeline with it.

use super::recording::To;
use super::*;
use crate::record::edit::{
    self as ed, Done, Edit, EditList, Ground, Lane, Lengths, Op, Taken, Turn,
};
use crate::record::moves::Store;
use crate::record::{LOOK_EVERY, Making, Parts, Session};
use idn_library::recording::{NamedFiles, Places, file_name_ok};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::path::Path;

#[cfg(test)]
mod store_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod through_tests;

/// A gesture's id, at most (characters).
const GESTURE_MAX: usize = 40;
/// A list's name, in words.
const NAME_WORDS: &str = "1 to 40 letters, digits, - or _";
/// Said when the command needs a list open.
pub(super) const NONE_OPEN: &str = "no edit list is open (edit_open opens one)";

/// The edit commands.
pub(super) fn is_edit_command(cmd: &str) -> bool {
    matches!(
        cmd,
        "edit"
            | "edit_open"
            | "edit_get"
            | "edit_undo"
            | "edit_redo"
            | "edit_history"
            | "edit_copy"
            | "edit_rename"
            | "edit_delete"
            | "edit_store"
    )
}

/// The edit commands that work while the desk is locked (reading).
pub(super) fn works_locked(cmd: &str) -> bool {
    matches!(cmd, "edit_get" | "edit_history")
}

/// A desk's edit list open (§M.37). Commands, the state and a load of the soundcheck
/// take their turns on it.
#[derive(Default)]
pub(super) struct Edits {
    open: Mutex<Option<Open>>,
}

/// The list open on the loaded recording: the list with its history, where it is kept,
/// what is recorded, and its hold.
struct Open {
    edit: Edit,
    store: Store,
    ground: Loaded,
    hold: Hold,
}

impl Open {
    /// What is recorded read again ([`Loaded::fresh`]); a recording found finished, the
    /// list's open-ended regions closed and saved ([`Edit::finish`]). Whether they were:
    /// the soundcheck then plays through the list as it is now.
    fn refresh(&mut self, now: bool) -> bool {
        if !self.ground.fresh(now) {
            return false;
        }
        // (Not saved: closed all the same, and saved with the next change.)
        self.edit.finish(&self.ground).unwrap_or(true)
    }
}

/// A list held by the desk that has it open (§M.37): an advisory lock on its lock file
/// beside it ([`ed::lock_file`]), so a second desk of the machine is refused it. The
/// system lets a lock go with its desk: a desk killed leaves none held. The file is
/// removed as the list is let go (closed, another opened, the recording changed).
struct Hold {
    path: PathBuf,
    file: Option<File>,
}

impl Hold {
    /// The list `name` kept in folder `dir` held (the folder made when it isn't there);
    /// `None`: another desk holds it.
    fn take(dir: &Path, name: &str) -> Result<Option<Hold>, String> {
        let file = ed::lock_file(name).ok_or_else(|| format!("name: {NAME_WORDS}"))?;
        let path = dir.join(file);
        let failed = |e: io::Error| format!("the edit list's lock: {e}");
        // (One stored in the library that another machine has open is that machine's.)
        if let Some(by) = idn_library::recording::held_by(dir, name) {
            return Err(held_on(name, &by));
        }
        std::fs::create_dir_all(dir).map_err(failed)?;
        // (A lock found held is looked at once more: the Node asks for a moment who
        // holds it.)
        let mut again = true;
        // (Taken again on the file there now when the desk that held it let it go, and
        // removed it, as it was opened here.)
        for _ in 0..3 {
            let f = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .open(&path)
                .map_err(failed)?;
            match f.try_lock() {
                Ok(()) => {}
                Err(std::fs::TryLockError::WouldBlock) if again => {
                    again = false;
                    std::thread::sleep(std::time::Duration::from_millis(30));
                    continue;
                }
                Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
                Err(std::fs::TryLockError::Error(e)) => return Err(failed(e)),
            }
            if still_there(&f, &path) {
                return Ok(Some(Hold {
                    path,
                    file: Some(f),
                }));
            }
        }
        Err("the edit list's lock: taken and let go meanwhile; try again".into())
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        // (Removed while still held: a desk that opened it meanwhile finds it gone.)
        let _ = std::fs::remove_file(&self.path);
        drop(self.file.take());
    }
}

/// Whether the file at `path` is still `f`.
#[cfg(unix)]
fn still_there(f: &File, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (f.metadata(), std::fs::metadata(path)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

#[cfg(not(unix))]
fn still_there(_: &File, path: &Path) -> bool {
    path.is_file()
}

/// How long the Node keeping a mirror is waited for when asked about a list
/// ([`ask_node`]): it answers between two steps of its mirror.
#[cfg(not(test))]
const ASK_WAIT: Duration = Duration::from_secs(5);
#[cfg(test)]
const ASK_WAIT: Duration = Duration::from_millis(400);

/// The Node keeping the mirror in `dir` asked about the list `name`, and waited for:
/// from then the list is here when the library has it, and marked when another machine
/// has it open. Refused when the Node didn't answer in [`ASK_WAIT`].
fn ask_node(dir: &Path, name: &str) -> Result<(), String> {
    use idn_library::recording as rec;
    rec::ask(dir, name).map_err(|e| format!("the edit list's question: {e}"))?;
    let until = Instant::now() + ASK_WAIT;
    while rec::ask_waiting(dir, name) {
        if Instant::now() >= until {
            rec::ask_done(dir, name);
            return Err(format!(
                "the edit list {name}: the library was not asked in time (the recording \
                 is still being taken); try again"
            ));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

/// Said when another desk holds the list `name`.
fn held_elsewhere(name: &str) -> String {
    format!("the edit list {name} is open on another desk of this machine")
}

/// Said when another machine has the list `name` open (`by`: its name).
fn held_on(name: &str, by: &str) -> String {
    format!("the edit list {name} is open on {by}")
}

/// The list open here found open on another machine too (marked so beside it by the
/// Node, for one stored in the library; §M.37): that machine was first, so it is closed
/// here, the recording played as recorded; event `edit_opened {name: null, closed,
/// held_by}`. The list and the machine, when there was one.
pub(super) fn held_look(sh: &Shared) -> Option<(String, String)> {
    let mut slot = sh.edits.open.lock_ok();
    let o = slot.as_ref()?;
    let name = o.edit.list.edit.clone();
    let by = idn_library::recording::held_by(o.hold.path.parent()?, &name)?;
    drop(slot.take());
    drop(slot);
    plays(sh, None);
    sh.events.put(idn_web::problems::event(
        "edit_opened",
        "warning",
        &format!("Edit list {name} closed here: it is open on {by}"),
        json!({ "name": null, "closed": name, "held_by": by }),
    ));
    sh.version.bump();
    Some((name, by))
}

/// The recording the soundcheck has loaded: its folder, its folder's name and its rate.
struct Here {
    dir: PathBuf,
    name: String,
    rate: u32,
}

/// What telling a list's change needs of it, read under its lock: its name, rate and
/// lanes.
struct Told {
    name: String,
    rate: u32,
    lanes: BTreeSet<Lane>,
}

impl Told {
    fn of(o: &Open) -> Told {
        let l = &o.edit.list;
        Told {
            name: l.edit.clone(),
            rate: l.rate,
            lanes: l.regions.iter().map(|r| r.lane).collect(),
        }
    }
}

/// The loaded recording as a list's operations know it ([`Ground`]): its tracks by
/// their number (the manifest's `channel`, as their waveform data has it; without one,
/// from 1 in the folder's order), the samples each has now and its length ([`Session::ground`]), and each
/// track's file, for its zero crossings.
struct Loaded {
    dir: PathBuf,
    lengths: Lengths,
    files: Vec<(u32, PathBuf)>,
    /// When it was read: a recording being made is read again as it grows.
    read: Instant,
}

impl Loaded {
    fn read(dir: &Path) -> Result<Loaded, String> {
        let s = Session::open_now(dir).map_err(|e| format!("the recording: {e}"))?;
        // (By the session's own numbers, in its order: the two list the same files.)
        let files = idn_library::recording::RecordingFolder::new(dir)
            .track_files()
            .map_err(|e| format!("the recording's tracks: {e}"))?
            .into_iter()
            .zip(s.lanes())
            .map(|((_, p), (n, _))| (n, p))
            .collect();
        Ok(Loaded {
            dir: dir.to_owned(),
            lengths: s.ground(),
            files,
            read: Instant::now(),
        })
    }

    /// A recording being made read again: at once (`now`), else when it was last read
    /// [`LOOK_EVERY`] ago or more. (Kept as it was when it can't be read now.) Whether it
    /// was found finished.
    fn fresh(&mut self, now: bool) -> bool {
        if self.lengths.growing
            && (now || self.read.elapsed() >= LOOK_EVERY)
            && let Ok(l) = Loaded::read(&self.dir)
            // (Only paused: it may go on, and a region closed now would end too soon.)
            && (l.lengths.growing || crate::record::making(&self.dir) == Making::Ended)
        {
            *self = l;
            return !self.lengths.growing;
        }
        false
    }
}

impl Ground for Loaded {
    fn tracks(&self) -> Vec<u32> {
        self.lengths.tracks()
    }

    fn len(&self, lane: Lane) -> Option<u64> {
        self.lengths.len(lane)
    }

    fn growing(&self) -> bool {
        self.lengths.growing
    }

    fn zero(&self, track: u32, at: u64, within: u64) -> Option<u64> {
        let len = self.lengths.len(Lane::Track(track))?;
        let (_, path) = self.files.iter().find(|(n, _)| *n == track)?;
        zero_crossing(path, len, at, within)
    }
}

/// The zero crossing of the sound in the track file at `path` (`len` samples of it
/// there) nearest sample `at`, no further than `within` away: the first sample after a
/// change of sign, or one that is 0 (its channels summed); the earlier of two as near.
/// `None`: none there. A short read (`within` is 50 ms at most), on the command's thread.
fn zero_crossing(path: &Path, len: u64, at: u64, within: u64) -> Option<u64> {
    let lo = at.saturating_sub(within);
    let to = at.saturating_add(within).min(len.checked_sub(1)?);
    if to < lo {
        return None;
    }
    // (From the sample before: a change of sign at the span's first sample counts.)
    let from = lo.saturating_sub(1);
    let n = usize::try_from(to - from + 1).ok()?;
    let mut p = Parts::open(path).ok()?;
    p.seek(from).ok()?;
    let mut out = vec![Vec::new(); usize::from(p.channels.max(1))];
    let got = p.read(n, &mut out).ok()?;
    let sum = |i: usize| -> f32 { out.iter().map(|c| c.get(i).copied().unwrap_or(0.0)).sum() };
    (1..got)
        .filter(|&i| {
            let (a, b) = (sum(i - 1), sum(i));
            b == 0.0 || (a < 0.0) != (b < 0.0)
        })
        .map(|i| from + i as u64)
        .filter(|s| *s >= lo)
        .min_by_key(|s| s.abs_diff(at))
}

/// A cut fade of `ms` milliseconds in samples at `rate`.
fn cut_fade(rate: u32, ms: u64) -> u64 {
    u64::from(rate) * ms / 1000
}

/// Which edit list an export or waveform data goes through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EditAsked<'a> {
    /// The list open on that recording, if one is.
    Open,
    /// None: as recorded.
    Recorded,
    /// The recording's list of that name.
    Named(&'a str),
}

/// An edit list an export or waveform data goes through: as its file holds it (its
/// markers, where the recorded ones show), made ready to play, and what is recorded
/// (what the mix moves are read through it on).
pub(super) struct Through {
    pub(super) list: EditList,
    pub(super) plan: Arc<ed::play::Plan>,
    pub(super) lengths: Lengths,
}

impl Through {
    /// `list` on what is recorded (`g`), its cut edges faded over `fade_ms`.
    fn of(list: EditList, g: &Loaded, fade_ms: u64) -> Through {
        let plan = ed::play::Plan::new(&list, g, cut_fade(list.rate, fade_ms));
        Through {
            list,
            plan: Arc::new(plan),
            lengths: g.lengths.clone(),
        }
    }
}

/// The list open on the recording `here`, or refused.
fn open_on<'a>(slot: &'a mut Option<Open>, here: &Here) -> Result<&'a mut Open, String> {
    slot.as_mut()
        .filter(|o| o.ground.dir == here.dir)
        .ok_or_else(|| NONE_OPEN.to_owned())
}

fn no_list(name: &str) -> String {
    format!("name: the recording has no edit list {name}")
}

/// Said when `edit_open` with no `store` names a list the recording hasn't.
fn not_made(name: &str) -> String {
    format!("{} (give store to make one)", no_list(name))
}

/// Both names a list's; `to` taken (in either place) refused by the caller.
fn names_ok(from: &str, to: &str) -> Result<(), String> {
    if !file_name_ok(from) {
        return Err(format!("from: {NAME_WORDS}"));
    }
    if !file_name_ok(to) {
        return Err(format!("to: {NAME_WORDS}"));
    }
    Ok(())
}

fn taken(name: &str) -> String {
    format!("to: the recording has an edit list {name} already")
}

/// `edit_get`'s `lanes`: absent or `"all"`, every lane; else a list of lanes (`"all"`
/// for the cut lane, a track's number).
fn lanes_of(v: &Value) -> Result<Option<Vec<Lane>>, String> {
    let bad = || "lanes: \"all\" or a list of lanes (\"all\": the cut lane; track numbers)";
    match v {
        Value::Null => Ok(None),
        Value::String(s) if s == "all" => Ok(None),
        Value::Array(a) => a
            .iter()
            .map(|x| Lane::parse(x).ok_or_else(|| bad().to_owned()))
            .collect::<Result<Vec<Lane>, String>>()
            .map(Some),
        _ => Err(bad().to_owned()),
    }
}

/// A place given in samples (`key`) or seconds (`key_s`) at `rate`.
fn place(
    samples: Option<u64>,
    secs: Option<f64>,
    rate: u32,
    key: &str,
) -> Result<Option<u64>, String> {
    match (samples, secs) {
        (Some(s), _) => Ok(Some(s)),
        (None, Some(t)) if t.is_finite() && t >= 0.0 => {
            Ok(Some((t * f64::from(rate)).round() as u64))
        }
        (None, Some(_)) => Err(format!("{key}_s: seconds, not below 0")),
        (None, None) => Ok(None),
    }
}

/// `edit_opened {name, made?}` (null: none open, the recording as recorded; `made`: the
/// list was made as it was opened).
fn say_opened(sh: &Shared, name: Option<&str>, made: bool) {
    let text = match name {
        Some(n) if made => format!("Edit list {n} made and open"),
        Some(n) => format!("Edit list {n} open"),
        None => "No edit list open: the recording as recorded".to_owned(),
    };
    let mut fields = json!({ "name": name });
    if made {
        fields["made"] = json!(true);
    }
    sh.events.put(idn_web::problems::event(
        "edit_opened",
        "info",
        &text,
        fields,
    ));
}

/// `edit_changed` for a step, an undo or a redo of list `edit` (`by`: who, when known).
fn say_changed(sh: &Shared, edit: &str, d: &Done, by: Option<&str>) {
    let mut fields = json!({
        "edit": edit,
        "rev": d.rev,
        "changed": d.changed,
        "removed": d.removed,
        "added": d.added,
        "markers": d.markers,
        "description": d.description,
    });
    if let Some(b) = by {
        fields["by"] = json!(b);
    }
    sh.events.put(idn_web::problems::event(
        "edit_changed",
        "info",
        &format!("Edit list {edit}: {}", d.description),
        fields,
    ));
}

/// The soundcheck plays through the list open now (none: as recorded), from its next
/// blocks on; `rippled`: the change was a ripple, which moved every lane so (nothing, when it
/// moved some lanes alone).
fn plays(sh: &Shared, rippled: Option<&[(u64, i64)]>) {
    let fade_ms = sh.said.settings().edit_cut_fade_ms;
    let plan = sh.edits.open.lock_ok().as_ref().map(|o| {
        Arc::new(ed::play::Plan::new(
            &o.edit.list,
            &o.ground,
            cut_fade(o.edit.list.rate, fade_ms),
        ))
    });
    super::moves::timeline_switch(sh, rippled.is_some(), || {
        if let Some(sc) = sh.soundcheck.lock_ok().as_ref() {
            sc.set_plan(plan, rippled.unwrap_or_default());
        }
    });
    // (The mix moves are read through the list: placed again on its timeline.)
    super::moves::placed_again(sh);
}

/// The recording followed is finished (§M.36): the list open on it has its open-ended
/// regions closed at what was recorded, saved (no step of the history), and is played
/// as it is now.
pub(super) fn finished(sh: &Shared) {
    let closed = sh
        .edits
        .open
        .lock_ok()
        .as_mut()
        .is_some_and(|o| o.refresh(true));
    if closed {
        plays(sh, None);
        sh.version.bump();
    }
}

/// The list open let go (the desk stops): another desk may open it.
pub(super) fn let_go(sh: &Shared) {
    let was = sh.edits.open.lock_ok().take();
    drop(was);
}

/// Sample `x` of a list at `rate` at another rate, `own`.
fn at_rate(x: u64, own: u32, rate: u32) -> u64 {
    if own == rate || rate == 0 {
        x
    } else {
        u64::try_from(u128::from(x) * u128::from(own) / u128::from(rate)).unwrap_or(u64::MAX)
    }
}

/// A ripple's place and length at rate `own` (the list's at `rate`).
fn ripple_at(r: &ed::Ripple, own: u32, rate: u32) -> (u64, i64) {
    let by = i64::try_from(at_rate(r.by.unsigned_abs(), own, rate)).unwrap_or(i64::MAX);
    (at_rate(r.from, own, rate), if r.by < 0 { -by } else { by })
}

/// Whether a ripple moves the control at `keys` (§M.37): with the cut lane, every
/// control; else the controls of the channels whose tracks' lanes it moved (`lanes`: the
/// list's).
fn ripple_moves(r: &ed::Ripple, keys: &[String], lanes: &BTreeSet<Lane>) -> bool {
    r.lanes.contains(&Lane::All) || r.lanes.contains(&ed::warp::lane_of(keys, lanes))
}

/// What `ripples` move in a mix version on a list's timeline (`rate`: the list's), as
/// `turns` say: what one done takes to a cut is answered (with its step's place in the
/// history), what one turned back took is put back where it was. Whether a line moved.
fn version_rippled(
    v: &mut crate::record::moves::Version,
    rate: u32,
    ripples: &[ed::Ripple],
    turns: &[Turn],
    lanes: &BTreeSet<Lane>,
) -> (bool, Vec<(usize, Taken)>) {
    use crate::record::moves::VersionLine;
    let mut moved = false;
    let mut taken = Vec::new();
    for (i, r) in ripples.iter().enumerate() {
        // (The version's samples at its own rate.)
        let (from, by) = ripple_at(r, v.rate, rate);
        let goes = |k: &[String]| ripple_moves(r, k, lanes);
        match turns.get(i) {
            Some(Turn::Forth { step, ripple }) => {
                let (m, lines) = v.rippled_taking(from, by, goes);
                moved |= m;
                if !lines.is_empty() {
                    let t = Taken {
                        ripple: *ripple,
                        version: v.name.clone(),
                        lines: lines.iter().map(VersionLine::json).collect(),
                    };
                    taken.push((*step, t));
                }
            }
            Some(Turn::Back(t)) => {
                let lines: Vec<VersionLine> = t
                    .iter()
                    .filter(|t| t.version == v.name)
                    .flat_map(|t| t.lines.iter().filter_map(VersionLine::of))
                    .collect();
                moved |= v.unrippled(from, by, &lines, goes);
            }
            None => moved |= v.rippled(from, by, goes),
        }
    }
    (moved, taken)
}

/// Where `ripples` put sample `at` (at rate `own`; the list's at `rate`) of the control at
/// `keys`, as they move a version's line of it.
fn ripple_place(
    keys: &[String],
    at: u64,
    (own, rate): (u32, u32),
    ripples: &[ed::Ripple],
    lanes: &BTreeSet<Lane>,
) -> u64 {
    ripples.iter().fold(at, |at, r| {
        if !ripple_moves(r, keys, lanes) {
            return at;
        }
        let (from, by) = ripple_at(r, own, rate);
        let cut = from.saturating_add_signed(by.min(0));
        if at >= from {
            at.saturating_add_signed(by)
        } else if at >= cut {
            cut
        } else {
            at
        }
    })
}

/// The edit list open on the recording in `dir`, with what is recorded there: what its
/// mix moves are read through (`None`: none open on it, the moves as recorded).
pub(super) fn open_on_dir(sh: &Shared, dir: &Path) -> Option<(EditList, Lengths)> {
    let g = sh.edits.open.lock_ok();
    let o = g.as_ref().filter(|o| o.ground.dir == dir)?;
    Some((o.edit.list.clone(), o.ground.lengths.clone()))
}

/// The edit list open held until dropped: whoever asks for it waits, as for a slow disk.
#[cfg(test)]
pub(super) fn held(sh: &Shared) -> impl Sized {
    sh.edits.open.lock_ok()
}

impl Console {
    /// The recording the soundcheck has loaded. Refused but on an offline desk with one.
    fn edit_here(&self) -> Result<Here, String> {
        if !self.shared.cfg.offline {
            return Err("an offline desk's command (start one on the recording)".into());
        }
        let g = self.shared.soundcheck.lock_ok();
        let sc = g.as_ref().ok_or("no recording is loaded")?;
        Ok(Here {
            dir: sc.dir().to_owned(),
            name: sc.name.clone(),
            rate: sc.rate(),
        })
    }

    /// The two places this machine keeps the lists of the recording in `dir` in (the mix
    /// versions' too).
    fn edit_places(&self, dir: &Path) -> Places {
        super::moves::places(&self.shared, dir)
    }

    /// Where the list `name` of the recording `here` is kept: this desk's local place
    /// first, then the recording's folder; `None`: in neither.
    fn edit_found(&self, here: &Here, name: &str) -> Option<Store> {
        self.edit_places(&here.dir).find(NamedFiles::Edit, name)
    }

    /// [`Self::edit_open_in`] with no store: the list `name` opened where it is kept,
    /// never made (one the recording hasn't is refused); `None`: none open.
    pub fn edit_open(&self, name: Option<&str>) -> Result<(), String> {
        self.edit_open_in(name, None).map(drop)
    }

    /// The edit list an offline desk edits on the loaded recording (§M.37): `name`,
    /// opened where it is kept (this machine first, then the recording's folder; a
    /// `store` that isn't that is refused: [`Self::edit_store`] moves it); when the
    /// recording has none of that name, made in `store` ([`Store::Local`]: on this
    /// machine only), and refused with no `store`. Refused too, when not kept on this
    /// machine, while another machine has a list of that name open (marked beside the
    /// recording): no second list of one name is made. `None`: none, the recording as
    /// recorded. Refused while another desk of the machine has that list open; held by
    /// this one until it lets it go. Ends a gesture. Event `edit_opened {name, made?}`.
    /// Whether the list was made.
    pub fn edit_open_in(&self, name: Option<&str>, store: Option<Store>) -> Result<bool, String> {
        let here = self.edit_here()?;
        // (A touch that ended is on the timeline of the list open until now.)
        super::moves::touches_written(&self.shared, &here.dir);
        let Some(n) = name else {
            if store.is_some() {
                return Err("store: a list's (give name)".into());
            }
            let was = self.shared.edits.open.lock_ok().take();
            if was.is_some() {
                self.edit_plays();
                say_opened(&self.shared, None, false);
                self.bump();
            }
            return Ok(false);
        };
        if !file_name_ok(n) {
            return Err(format!("name: {NAME_WORDS}"));
        }
        let max = self.shared.said.settings().edit_history_max;
        // (One this machine hasn't may be in the library since a moment, or open on
        // another machine: on a mirror the Node asks the library before one is made.)
        if self.shared.cfg.mirror && self.edit_found(&here, n).is_none() {
            ask_node(&here.dir, n)?;
        }
        let mut slot = self.shared.edits.open.lock_ok();
        let elsewhere = |at: Store| {
            format!(
                "the edit list {n} is stored {} (edit_store moves it)",
                super::moves::stored(at)
            )
        };
        if let Some(o) = slot
            .as_mut()
            .filter(|o| o.ground.dir == here.dir && o.edit.list.edit == n)
        {
            if store.is_some_and(|s| s != o.store) {
                return Err(elsewhere(o.store));
            }
            o.edit.gesture_end();
            return Ok(false);
        }
        let found = self.edit_found(&here, n);
        // (One another machine has open may not be in the recording's folder here yet: a
        // list made here meanwhile would be a second one of its name.)
        let held = || idn_library::recording::held_by(&here.dir, n).map(|by| held_on(n, &by));
        let store = match (found, store) {
            // (One in the library another machine has open: said so first.)
            (Some(f), Some(s)) if f != s => {
                let open_there = if f == Store::Library { held() } else { None };
                return Err(open_there.unwrap_or_else(|| elsewhere(f)));
            }
            (Some(f), _) => f,
            (None, None) => return Err(held().unwrap_or_else(|| not_made(n))),
            (None, Some(s)) => match held() {
                Some(e) => return Err(e),
                None => s,
            },
        };
        let places = self.edit_places(&here.dir);
        let folder = places.dir(store);
        let hold = Hold::take(folder, n)?.ok_or_else(|| held_elsewhere(n))?;
        let ground = Loaded::read(&here.dir)?;
        let edit = Edit::open(folder, n, here.rate, &ground, max)
            .map_err(|e| format!("edit list {n}: {e}"))?;
        *slot = Some(Open {
            edit,
            store,
            ground,
            hold,
        });
        drop(slot);
        self.edit_plays();
        let made = found.is_none();
        say_opened(&self.shared, Some(n), made);
        self.bump();
        Ok(made)
    }

    /// The list `name` an offline desk is started on (`OfflineConfig::edit`): opened
    /// as [`Self::edit_open`] opens it; one the recording hasn't is not made, the desk
    /// started with none open (said in the log).
    pub(super) fn edit_start(&self, name: &str) -> Result<(), String> {
        match self.edit_open(Some(name)) {
            Err(e) if e == not_made(name) => {
                idn_open_protocol::log::log(&format!("mixer: no edit list open ({e})"));
                Ok(())
            }
            r => r,
        }
    }

    /// One step of the list open (§M.37): `ops` (`[{"op": "split", …}, …]`) all done or
    /// none. With `rev`, refused when the list's is another ("stale (the list's rev is
    /// N)"); commands that follow each other with one `gesture` (1 to 40 characters) are
    /// one step of the history. Answered with `{rev, changed, removed, added, markers,
    /// places, description}`; event `edit_changed`.
    pub fn edit_ops(
        &self,
        ops: &Value,
        description: Option<&str>,
        rev: Option<u64>,
        gesture: Option<&str>,
    ) -> Result<Value, String> {
        self.edit_step(ops, description, rev, gesture, None)
    }

    fn edit_step(
        &self,
        ops: &Value,
        description: Option<&str>,
        rev: Option<u64>,
        gesture: Option<&str>,
        by: Option<&str>,
    ) -> Result<Value, String> {
        let here = self.edit_here()?;
        self.not_in_use(&here.dir, To::ChangeEdit)?;
        if let Some(g) = gesture
            && (g.is_empty() || g.chars().count() > GESTURE_MAX)
        {
            return Err(format!("gesture: 1 to {GESTURE_MAX} characters"));
        }
        let ops = Op::parse_all(ops, here.rate)?;
        let mut slot = self.shared.edits.open.lock_ok();
        let o = open_on(&mut slot, &here)?;
        let finished = o.refresh(true);
        let was = o.edit.list.rev;
        let done = o.edit.apply(&ops, description, rev, gesture, &o.ground);
        let told = Told::of(o);
        drop(slot);
        if finished {
            self.edit_plays();
        }
        let done = done.map_err(|r| r.to_string())?;
        self.edit_told(&here, &told, &done, was, by);
        Ok(done.json())
    }

    /// What a step, an undo or a redo did, told when it changed the list; the mix
    /// versions on its timeline, a touch under way and the place played moved with what
    /// it moved along the timeline (§M.37).
    fn edit_told(&self, here: &Here, told: &Told, done: &Done, was: u64, by: Option<&str>) {
        if done.rev == was {
            return;
        }
        // (What moved every lane along the timeline: the place played goes with it.)
        let moved: Vec<(u64, i64)> = done
            .ripples
            .iter()
            .filter(|r| r.lanes.contains(&Lane::All))
            .map(|r| (r.from, r.by))
            .collect();
        {
            // (A touch's end waits: it is written where it is once all has moved.)
            let _turn = super::moves::touch_turn(&self.shared);
            // (And one begun now waits until the new timeline plays.)
            let _rippling = super::moves::rippling(&self.shared);
            if done.ripples.is_empty() {
                self.edit_plays();
            } else {
                let place = self.edit_ripple(here, told, done);
                plays(&self.shared, Some(&moved));
                super::moves::touches_switched(&self.shared, &here.dir, &place);
            }
        }
        say_changed(&self.shared, &told.name, done, by);
        self.bump();
    }

    /// The mix versions on the timeline of the list `told`, and a touch under way, moved
    /// with what `done` moved along it; what its ripples took to a cut kept with their
    /// steps, so an undo puts it back where it was. The caller holds the touch's turn
    /// and the ripple's. Where it puts a control's sample.
    fn edit_ripple(&self, here: &Here, told: &Told, done: &Done) -> super::moves::Place {
        let (tx, rx) = std::sync::mpsc::channel();
        let first = {
            let (sh, dir) = (self.shared.clone(), here.dir.clone());
            let (name, rate, lanes) = (told.name.clone(), told.rate, told.lanes.clone());
            let (ripples, turns) = (done.ripples.clone(), done.turns.clone());
            Box::new(move || {
                let mut taken = Vec::new();
                super::moves::versions_on_list(&sh, &dir, &name, rate, |v| {
                    let (moved, mut t) = version_rippled(v, rate, &ripples, &turns, &lanes);
                    taken.append(&mut t);
                    moved
                });
                let _ = tx.send(taken);
            })
        };
        let place: super::moves::Place = {
            let rates = (self.shared.rate, told.rate);
            let (ripples, lanes) = (done.ripples.clone(), told.lanes.clone());
            Arc::new(move |k: &[String], at: u64| ripple_place(k, at, rates, &ripples, &lanes))
        };
        super::moves::touch_moved(&self.shared, &here.dir, first, place.clone());
        // (Each step done keeps what its ripples took now: nothing, when they took none.)
        let mut steps: BTreeMap<usize, Vec<Taken>> = done
            .turns
            .iter()
            .filter_map(|t| match t {
                Turn::Forth { step, .. } => Some((*step, Vec::new())),
                Turn::Back(_) => None,
            })
            .collect();
        for (step, t) in rx.recv().unwrap_or_default() {
            steps.entry(step).or_default().push(t);
        }
        if steps.is_empty() {
            return place;
        }
        let mut slot = self.shared.edits.open.lock_ok();
        if let Some(o) = slot
            .as_mut()
            .filter(|o| o.ground.dir == here.dir && o.edit.list.edit == told.name)
        {
            // (Not kept: an undo leaves those lines where the cut put them.)
            let _ = o.edit.keep_taken(done.rev, steps);
        }
        place
    }

    /// The soundcheck plays through the list open now (none: as recorded), from its
    /// next blocks on.
    pub(super) fn edit_plays(&self) {
        plays(&self.shared, None);
    }

    /// The desk's fade for an edit list's cut edges, milliseconds.
    fn edit_cut_fade_ms(&self) -> u64 {
        self.shared.said.settings().edit_cut_fade_ms
    }

    /// The edit list an export or waveform data of the recording in `dir` (its folder
    /// named `recording`) goes through, as it is now, made ready to play with the desk's
    /// cut fade; `None`: as recorded. [`EditAsked::Open`]: the list open on that
    /// recording, when one is. A list named is the one open when it is that one, else
    /// read from where it is kept (this desk's local folder for the recording first,
    /// then the recording's folder); refused when the recording has none of that name.
    pub(super) fn edit_through(
        &self,
        dir: &Path,
        recording: &str,
        name: EditAsked<'_>,
    ) -> Result<Option<Through>, String> {
        let fade_ms = self.edit_cut_fade_ms();
        let named = match name {
            EditAsked::Recorded => return Ok(None),
            EditAsked::Open => None,
            EditAsked::Named(n) => {
                if !file_name_ok(n) {
                    return Err(format!("edit: {NAME_WORDS}, or false"));
                }
                Some(n)
            }
        };
        {
            let mut slot = self.shared.edits.open.lock_ok();
            if let Some(o) = slot.as_mut().filter(|o| {
                o.ground.dir.as_path() == dir && named.is_none_or(|n| o.edit.list.edit == n)
            }) {
                let finished = o.refresh(true);
                let through = Through::of(o.edit.list.clone(), &o.ground, fade_ms);
                drop(slot);
                if finished {
                    self.edit_plays();
                }
                return Ok(Some(through));
            }
        }
        let Some(n) = named else {
            return Ok(None);
        };
        let ground = Loaded::read(dir)?;
        let places = self.edit_places(dir);
        let list = [Store::Local, Store::Library]
            .into_iter()
            .find_map(|s| EditList::load(places.dir(s), n).transpose())
            .transpose()
            .map_err(|e| format!("edit list {n}: {e}"))?
            .ok_or_else(|| format!("edit: {recording} has no edit list {n}"))?;
        Ok(Some(Through::of(list, &ground, fade_ms)))
    }

    /// The last `steps` steps of the list open turned back (1 at least): answered as a
    /// step is; event `edit_changed`.
    pub fn edit_undo(&self, steps: usize) -> Result<Value, String> {
        self.edit_walk(Some(steps), true, None)
    }

    /// The last `steps` steps turned back done again (1 at least): answered as a step
    /// is; event `edit_changed`.
    pub fn edit_redo(&self, steps: usize) -> Result<Value, String> {
        self.edit_walk(Some(steps), false, None)
    }

    fn edit_walk(
        &self,
        steps: Option<usize>,
        back: bool,
        by: Option<&str>,
    ) -> Result<Value, String> {
        let here = self.edit_here()?;
        self.not_in_use(&here.dir, To::ChangeEdit)?;
        let n = steps.unwrap_or(1);
        if n == 0 {
            return Err("steps: 1 or more".into());
        }
        let mut slot = self.shared.edits.open.lock_ok();
        let o = open_on(&mut slot, &here)?;
        let was = o.edit.list.rev;
        let done = if back { o.edit.undo(n) } else { o.edit.redo(n) };
        let done = done.map_err(|r| r.to_string())?;
        let told = Told::of(o);
        drop(slot);
        self.edit_told(&here, &told, &done, was, by);
        Ok(done.json())
    }

    /// The history of the list open: `{"steps": [{n, description, at_ms, ops}],
    /// "position"}` (the steps before `position` are done).
    pub fn edit_history(&self) -> Result<Value, String> {
        let here = self.edit_here()?;
        let mut slot = self.shared.edits.open.lock_ok();
        let o = open_on(&mut slot, &here)?;
        Ok(o.edit.history.json())
    }

    /// A list of the loaded recording (`name`; `None`: the one open), or the regions of
    /// `lanes` that touch the span from `from` to `to` (samples on the timeline):
    /// `{edit, rate, rev, frames, regions, markers, store}`. Another list than the one
    /// open is read from where it is kept, not opened.
    pub fn edit_get(
        &self,
        name: Option<&str>,
        lanes: Option<&[Lane]>,
        from: Option<u64>,
        to: Option<u64>,
    ) -> Result<Value, String> {
        let here = self.edit_here()?;
        let span = match (from, to) {
            (None, None) => None,
            (a, b) => Some((a.unwrap_or(0), b.unwrap_or(u64::MAX))),
        };
        if span.is_some_and(|(a, b)| a >= b) {
            return Err("from: before to".into());
        }
        {
            let mut slot = self.shared.edits.open.lock_ok();
            if let Some(o) = slot
                .as_mut()
                .filter(|o| o.ground.dir == here.dir && name.is_none_or(|n| o.edit.list.edit == n))
            {
                let finished = o.refresh(false);
                let mut v = o.edit.list.get(lanes, span, &o.ground);
                v["store"] = json!(o.store.name());
                drop(slot);
                if finished {
                    self.edit_plays();
                }
                return Ok(v);
            }
        }
        let n = name.ok_or(NONE_OPEN)?;
        if !file_name_ok(n) {
            return Err(format!("name: {NAME_WORDS}"));
        }
        let store = self.edit_found(&here, n).ok_or_else(|| no_list(n))?;
        let list = EditList::load(self.edit_places(&here.dir).dir(store), n)
            .map_err(|e| format!("edit list {n}: {e}"))?
            .ok_or_else(|| no_list(n))?;
        let ground = Loaded::read(&here.dir)?;
        let mut v = list.get(lanes, span, &ground);
        v["store"] = json!(store.name());
        Ok(v)
    }

    /// The loaded recording's list `from` copied as `to` (made locally, on this machine
    /// only; its history is not copied). Refused when the recording has a list `to`.
    pub fn edit_copy(&self, from: &str, to: &str) -> Result<(), String> {
        let here = self.edit_here()?;
        names_ok(from, to)?;
        let _turn = self.shared.edits.open.lock_ok();
        let store = self.edit_found(&here, from).ok_or_else(|| no_list(from))?;
        if self.edit_found(&here, to).is_some() {
            return Err(taken(to));
        }
        let places = self.edit_places(&here.dir);
        ed::copy_list(places.dir(store), from, places.dir(Store::Local), to)
            .map_err(|e| format!("the edit list couldn't be copied: {e}"))?;
        self.bump();
        Ok(())
    }

    /// The loaded recording's list `from` renamed `to`, where it is kept, its history
    /// with it, and the mix versions made on it following (they name their list). The one
    /// open goes on under its new name (event `edit_opened`), held by this desk. Refused
    /// when the recording has a list `to`, and for a list another desk has open.
    pub fn edit_rename(&self, from: &str, to: &str) -> Result<(), String> {
        let here = self.edit_here()?;
        self.not_in_use(&here.dir, To::ChangeEdit)?;
        names_ok(from, to)?;
        let mut slot = self.shared.edits.open.lock_ok();
        let open = slot
            .as_mut()
            .filter(|o| o.ground.dir == here.dir && o.edit.list.edit == from);
        let store = match &open {
            Some(o) => o.store,
            None => self.edit_found(&here, from).ok_or_else(|| no_list(from))?,
        };
        if self.edit_found(&here, to).is_some() {
            return Err(taken(to));
        }
        let places = self.edit_places(&here.dir);
        let folder = places.dir(store);
        // (The list held while it is renamed: by this desk when it is open here.)
        let old = match &open {
            Some(_) => None,
            None => Some(Hold::take(folder, from)?.ok_or_else(|| held_elsewhere(from))?),
        };
        let new = Hold::take(folder, to)?.ok_or_else(|| held_elsewhere(to))?;
        ed::rename_list(folder, from, to)
            .map_err(|e| format!("the edit list couldn't be renamed: {e}"))?;
        drop(old);
        let renamed = match open {
            Some(o) => {
                o.edit.gesture_end();
                to.clone_into(&mut o.edit.list.edit);
                // (The old name let go: its lock's file removed.)
                drop(std::mem::replace(&mut o.hold, new));
                true
            }
            None => false,
        };
        drop(slot);
        // (The mix versions on its timeline say the list they were made on: its new name.)
        super::moves::versions_on_list(&self.shared, &here.dir, from, here.rate, |v| {
            v.edit = Some(to.to_owned());
            true
        });
        if renamed {
            say_opened(&self.shared, Some(to), false);
        }
        self.bump();
        Ok(())
    }

    /// The loaded recording's list `name` deleted where it is kept, with its history; the
    /// mix versions made on it name no list from then on (read as made with none open).
    /// Refused for the one open, here or on another desk. How many versions that changed.
    pub fn edit_delete(&self, name: &str) -> Result<usize, String> {
        let here = self.edit_here()?;
        self.not_in_use(&here.dir, To::ChangeEdit)?;
        if !file_name_ok(name) {
            return Err(format!("name: {NAME_WORDS}"));
        }
        let slot = self.shared.edits.open.lock_ok();
        if slot
            .as_ref()
            .is_some_and(|o| o.ground.dir == here.dir && o.edit.list.edit == name)
        {
            return Err("the edit list is open: open another first (edit_open)".into());
        }
        let store = self.edit_found(&here, name).ok_or_else(|| no_list(name))?;
        let places = self.edit_places(&here.dir);
        let at = places.dir(store);
        let hold = Hold::take(at, name)?.ok_or_else(|| held_elsewhere(name))?;
        NamedFiles::Edit
            .remove(at, name)
            .map_err(|e| format!("the edit list couldn't be deleted: {e}"))?;
        drop(hold);
        places.tidy(store);
        drop(slot);
        // (The mix versions on its timeline name a list that is gone no more.)
        let versions =
            super::moves::versions_on_list(&self.shared, &here.dir, name, here.rate, |v| {
                v.edit = None;
                true
            });
        self.bump();
        Ok(versions)
    }

    /// The loaded recording's list `name` moved with its history to `to` (§M.37): the one
    /// kept in the other place, written whole in the new place (through temporary files),
    /// then removed where it was (never lost on an error). Refused when `to` has a list of
    /// that name already (another machine's, stored in the library) unless `replace`; the
    /// one replaced is kept there as `.bak`. Refused for a list another desk has open, and
    /// over the one open. The one open goes on from its new place, its history with it.
    /// Event `edit_stored {recording, name, store}`. Already there: nothing to do.
    pub fn edit_store(&self, name: &str, to: Store, replace: bool) -> Result<(), String> {
        let here = self.edit_here()?;
        self.not_in_use(&here.dir, To::StoreEdit)?;
        if !file_name_ok(name) {
            return Err(format!("name: {NAME_WORDS}"));
        }
        let from = to.other();
        let places = self.edit_places(&here.dir);
        let has = |s: Store| NamedFiles::Edit.there(places.dir(s), name);
        let mut slot = self.shared.edits.open.lock_ok();
        // (The one in the other place is the one moved, also when both places have the
        // name: then over the one there, which is refused without `replace`.)
        match (has(from), has(to)) {
            (false, true) => return Ok(()),
            (false, false) => return Err(no_list(name)),
            (true, _) => {}
        }
        let open_in = |s: Store| {
            slot.as_ref().is_some_and(|o| {
                o.ground.dir == here.dir && o.edit.list.edit == name && o.store == s
            })
        };
        if open_in(to) {
            return Err(format!(
                "the edit list {name} stored {} is open: open another first (edit_open)",
                super::moves::stored(to)
            ));
        }
        let moving_open = open_in(from);
        // (The list moved and the one it replaces held by no other desk; the one open
        // held here.)
        let mine = if moving_open {
            None
        } else {
            Some(Hold::take(places.dir(from), name)?.ok_or_else(|| held_elsewhere(name))?)
        };
        let there = Hold::take(places.dir(to), name)?.ok_or_else(|| held_elsewhere(name))?;
        let moved = places.move_to(NamedFiles::Edit, name, to, replace);
        moved.map_err(|e| {
            if e.kind() == io::ErrorKind::AlreadyExists {
                format!(
                    "there is an edit list {name} stored {} already: replace: true stores \
                     this one over it",
                    super::moves::stored(to)
                )
            } else {
                format!("the edit list couldn't be moved: {e}")
            }
        })?;
        match slot.as_mut().filter(|_| moving_open) {
            Some(o) => {
                o.edit.gesture_end();
                o.edit.moved(places.dir(to));
                o.store = to;
                // (Where it was let go: its lock's file removed.)
                drop(std::mem::replace(&mut o.hold, there));
            }
            None => drop(there),
        }
        drop(mine);
        drop(slot);
        places.tidy(from);
        self.shared.events.emit(
            "edit_stored",
            "info",
            &format!(
                "Edit list {name} of {} stored {}",
                here.name,
                super::moves::stored(to)
            ),
            json!({"recording": here.name, "name": name, "store": to.name()}),
        );
        self.bump();
        Ok(())
    }

    /// The list open in the state: `{name, rev, seconds, can_undo, can_redo, undo, redo,
    /// store}` (`undo`, `redo`: the descriptions of the steps an undo or a redo would do
    /// now; `store`: `"local"` or `"library"`); null with none.
    pub fn edit_state(&self) -> Value {
        let Some(dir) = self
            .shared
            .soundcheck
            .lock_ok()
            .as_ref()
            .map(|sc| sc.dir().to_owned())
        else {
            return Value::Null;
        };
        let mut slot = self.shared.edits.open.lock_ok();
        let Some(o) = slot.as_mut().filter(|o| o.ground.dir == dir) else {
            return Value::Null;
        };
        let finished = o.refresh(false);
        let mut v = o.edit.state(&o.ground);
        v["store"] = json!(o.store.name());
        drop(slot);
        if finished {
            self.edit_plays();
        }
        v
    }

    /// The soundcheck loaded a recording, or none: the list open on another is closed
    /// (event `edit_opened {name: null}`); one on the recording loaded again stays, what
    /// is recorded read again.
    pub(super) fn edit_source(&self) {
        let dir = self
            .shared
            .soundcheck
            .lock_ok()
            .as_ref()
            .map(|sc| sc.dir().to_owned());
        let mut slot = self.shared.edits.open.lock_ok();
        let Some(o) = slot.as_mut() else {
            return;
        };
        if dir.as_ref() == Some(&o.ground.dir) {
            if let Ok(g) = Loaded::read(&o.ground.dir) {
                o.ground = g;
            }
            // (Finished meanwhile: closed. Not saved: saved with the next change.)
            let _ = o.edit.finish(&o.ground);
            o.edit.gesture_end();
            drop(slot);
            // (A soundcheck opened afresh plays as recorded until told.)
            self.edit_plays();
            return;
        }
        *slot = None;
        drop(slot);
        say_opened(&self.shared, None, false);
        self.bump();
    }

    /// An edit command by name and JSON body (`POST /api/v1/<cmd>`), `by` the caller's
    /// name when known: its answer (a step's for `edit`, `edit_undo` and `edit_redo`, the
    /// list for `edit_get`, the steps for `edit_history`, `{versions}` for `edit_delete`
    /// (the mix versions made on the list, that name it no more), `{made: true}` for an
    /// `edit_open` that made the list, else `{}`).
    pub(super) fn edit_command(
        &self,
        cmd: &str,
        v: &Value,
        by: Option<&str>,
    ) -> Result<Value, String> {
        use typed::Command as C;
        if !works_locked(cmd)
            && let Some((name, by)) = held_look(&self.shared)
        {
            return Err(format!("{}: closed here", held_on(&name, &by)));
        }
        match typed::parse(cmd, v)? {
            C::Edit(typed::EditStep {
                ops,
                description,
                rev,
                gesture,
            }) => self.edit_step(
                &Value::Array(ops),
                description.as_deref(),
                rev,
                gesture.as_deref(),
                by,
            ),
            C::EditOpen { name, store } => {
                let store = match store.as_deref() {
                    Some(s) => Some(Store::parse(s).ok_or("store: \"local\" or \"library\"")?),
                    None => None,
                };
                self.edit_open_in(name.as_deref(), store).map(|made| {
                    if made {
                        json!({ "made": true })
                    } else {
                        json!({})
                    }
                })
            }
            C::EditGet {
                name,
                lanes,
                from,
                to,
                from_s,
                to_s,
            } => {
                let lanes = lanes_of(&lanes)?;
                let rate = self.edit_here()?.rate;
                let from = place(from, from_s, rate, "from")?;
                let to = place(to, to_s, rate, "to")?;
                self.edit_get(name.as_deref(), lanes.as_deref(), from, to)
            }
            C::EditUndo { steps } => self.edit_walk(steps, true, by),
            C::EditRedo { steps } => self.edit_walk(steps, false, by),
            C::EditHistory {} => self.edit_history(),
            C::EditCopy { from, to } => self.edit_copy(&from, &to).map(|()| json!({})),
            C::EditRename { from, to } => self.edit_rename(&from, &to).map(|()| json!({})),
            C::EditDelete { name } => self.edit_delete(&name).map(|n| json!({ "versions": n })),
            C::EditStore { name, to, replace } => {
                let to = Store::parse(&to).ok_or("to: \"library\" or \"local\"")?;
                self.edit_store(&name, to, replace.unwrap_or(false))
                    .map(|()| json!({}))
            }
            _ => Err(format!("{cmd}: not an edit command")),
        }
    }

    /// An edit command run for `who` (its events say who), answered and written in the
    /// audit; `None` for another command.
    pub(super) fn edit_answer_as(
        &self,
        who: &idn_web::Who,
        cmd: &str,
        v: &Value,
    ) -> Option<Result<Value, String>> {
        if !is_edit_command(cmd) {
            return None;
        }
        let done = self.permits(who, cmd, v).and_then(|()| {
            if self.locked() && !works_locked(cmd) {
                Err("the desk is locked".to_owned())
            } else {
                self.edit_command(cmd, v, super::markers::by_of(who))
            }
        });
        self.audit
            .record(who, cmd, v, done.as_ref().err().map(String::as_str));
        Some(done)
    }
}
