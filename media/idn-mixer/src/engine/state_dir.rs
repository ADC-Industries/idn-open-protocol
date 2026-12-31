//! The desk's `state_dir`: held by one running desk, its files' names, and how they are read
//! as the desk starts.

use super::*;

/// A desk's hold on its `state_dir`: one running desk a folder, of this process and of any
/// other program of the machine ([`STATE_LOCK`]). (Two on one folder each saved its own
/// settings over the other's.)
pub(super) struct StateKept(Option<PathBuf>, #[allow(dead_code)] Option<std::fs::File>);

/// The file in a desk's `state_dir` its running desk holds locked. (A folder that isn't
/// there yet, or a file system without locks, is held within the process alone.)
pub(super) const STATE_LOCK: &str = "desk.lock";

/// The lock on the folder `at` taken: `Err` while another program's desk holds it.
fn lock_state(at: &std::path::Path) -> Result<Option<std::fs::File>, ()> {
    if !at.is_dir() {
        return Ok(None);
    }
    let Ok(f) = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(at.join(STATE_LOCK))
    else {
        return Ok(None);
    };
    match f.try_lock() {
        Ok(()) => Ok(Some(f)),
        Err(std::fs::TryLockError::WouldBlock) => Err(()),
        Err(std::fs::TryLockError::Error(_)) => Ok(None),
    }
}

/// The folders the process's running desks keep their state in.
static STATES: Mutex<std::collections::BTreeSet<PathBuf>> =
    Mutex::new(std::collections::BTreeSet::new());

impl StateKept {
    pub(super) fn take(dir: Option<&std::path::Path>) -> io::Result<StateKept> {
        let Some(dir) = dir else {
            return Ok(StateKept(None, None));
        };
        let at = std::fs::canonicalize(dir).or_else(|_| std::path::absolute(dir))?;
        if !STATES.lock_ok().insert(at.clone()) {
            return Err(idn_common::code::Code::InUse.io_as(
                io::ErrorKind::AddrInUse,
                format!(
                    "another desk of this program keeps its state in {}: drop it before this one \
                     starts, or give this one a `state_dir` of its own",
                    dir.display()
                ),
            ));
        }
        let Ok(lock) = lock_state(&at) else {
            STATES.lock_ok().remove(&at);
            return Err(idn_common::code::Code::InUse.io_as(
                io::ErrorKind::AddrInUse,
                format!(
                    "another program's desk keeps its state in {}: end it before this one \
                     starts, or give this one a `state_dir` of its own",
                    dir.display()
                ),
            ));
        };
        Ok(StateKept(Some(at), lock))
    }
}

impl Drop for StateKept {
    fn drop(&mut self) {
        if let Some(at) = &self.0 {
            STATES.lock_ok().remove(at);
        }
    }
}

/// Where the desk's current settings are kept, beside the snapshots.
pub(super) const DESK_FILE: &str = "desk.json";

/// Switchers' outputs the desk knows (§M.17).
pub(super) const SWITCHERS_FILE: &str = "switcher-inputs.json";

/// The saved snapshots.
pub(super) const SNAPSHOTS_FILE: &str = "snapshots.json";

/// The name of the snapshot last saved or recalled.
pub(super) const SNAPSHOT_FILE: &str = "snapshot.txt";

/// What was learned of the network sources' delays ([`kept_delays`]).
pub(super) const DELAYS_FILE: &str = "network-delays.json";

/// The channel count for the next start (§M.28, `channel_count`).
pub(super) const SHAPE_FILE: &str = "desk-shape.json";

/// The snapshots' order (§M.28).
pub(super) const SNAPSHOT_ORDER_FILE: &str = "snapshot-order.json";

/// Channel presets.
pub(super) const PRESETS_FILE: &str = "presets.json";

/// The channel count `channel_count` kept in `dir` for the next start, if any (1–64).
/// A damaged file is set aside and said (the start then takes the channels asked for).
pub fn saved_channel_count(dir: &std::path::Path) -> Option<usize> {
    kept_channels(dir).ok().flatten()
}

/// [`saved_channel_count`]; the error: the file can't be read now.
pub(super) fn kept_channels(dir: &std::path::Path) -> Result<Option<usize>, String> {
    let v: Value = load_state(Some(dir), SHAPE_FILE, |b| serde_json::from_slice(b).ok())?;
    Ok(v["channels"]
        .as_u64()
        .map(|n| n as usize)
        .filter(|n| (1..=64).contains(n)))
}

/// The desk's files that are there but couldn't be read, and why. None is saved over; the
/// snapshots, their order and the presets are read again ([`file_known`]), the desk and its
/// switchers taken once they can be ([`late_settings`]).
pub(super) type UnreadFiles = BTreeMap<&'static str, String>;

/// A saved file of the desk's (`file` in `dir`): empty when there is none, or a damaged one,
/// which is set aside and said. The error (said once): it can't be read now, and isn't to be
/// saved over (every preset would be lost for the one new).
pub(super) fn load_state<T: Default>(
    dir: Option<&std::path::Path>,
    file: &str,
    parse: impl FnOnce(&[u8]) -> Option<T>,
) -> Result<T, String> {
    let Some(dir) = dir else {
        return Ok(T::default());
    };
    let say = |why: &str| idn_open_protocol::log::log(&format!("mixer: {why}"));
    let read = idn_common::fsutil::read_or_busy(&dir.join(file), say, parse)?;
    Ok(read.unwrap_or_default())
}

/// The saved snapshots ([`load_each`]), each made what the settings of a desk of `n` channels
/// and `outputs` are made on loading (one that wasn't showed "changed" right after its
/// recall).
pub(super) fn load_snapshots(
    dir: Option<&std::path::Path>,
    n: usize,
    outputs: usize,
) -> Result<BTreeMap<String, Settings>, String> {
    let all: BTreeMap<String, Settings> = load_each(dir, SNAPSHOTS_FILE, "snapshots")?;
    let made = |(name, s): (String, Settings)| (name, s.normalised(n, outputs));
    Ok(all.into_iter().map(made).collect())
}

/// The saved channel presets ([`load_each`]).
pub(super) fn load_presets(
    dir: Option<&std::path::Path>,
) -> Result<BTreeMap<String, ChannelPreset>, String> {
    load_each(dir, PRESETS_FILE, "presets")
}

/// What `file` holds by name (`what`, for the log), each on its own: one this build can't
/// read is left out (said, and the file copied aside first so it isn't lost at the next
/// save); a damaged file is set aside whole (one bad entry, or a cut-off file, lost every
/// one before, then the next save wrote the empty list). The error: as [`load_state`]'s.
fn load_each<T: serde::de::DeserializeOwned>(
    dir: Option<&std::path::Path>,
    file: &str,
    what: &str,
) -> Result<BTreeMap<String, T>, String> {
    let all: BTreeMap<String, Value> = load_state(dir, file, |b| serde_json::from_slice(b).ok())?;
    let mut out = BTreeMap::new();
    let mut bad = Vec::new();
    for (name, v) in all {
        match serde_json::from_value::<T>(v) {
            Ok(t) => {
                out.insert(name, t);
            }
            Err(e) => bad.push(format!("{name} ({e})")),
        }
    }
    if !bad.is_empty()
        && let Some(dir) = dir
    {
        // A copy of its own (one per second before: a second load in the same second
        // replaced the first copy).
        let kept = match idn_common::fsutil::copy_aside(&dir.join(file)) {
            Ok(copy) => format!("the file kept as {}", copy.display()),
            Err(e) => format!("couldn't copy the file aside: {e}"),
        };
        idn_open_protocol::log::log(&format!(
            "mixer: {what} this build can't read, left out ({kept}): {}",
            bad.join(", ")
        ));
    }
    Ok(out)
}
