//! The desk's settings and its switcher inputs that couldn't be read as it started (a share
//! not mounted yet, a disk's passing error): tried again at growing waits
//! ([`ConsoleConfig::state_retry`]) and taken once they can be read, without a restart. What
//! was changed meanwhile is told apart by the settings the desk started with: a value nobody
//! touched comes from the file, one that was changed stays, and the event `state_unread`
//! names those.

use super::*;
use serde_json::Map;
use std::collections::BTreeSet;

/// How many of the values kept the event names (the count is always whole).
const NAMED: usize = 20;

/// The desk's files that are only read here.
const FILES: [&str; 2] = [DESK_FILE, SWITCHERS_FILE];

/// The files of [`FILES`] this desk started without.
#[derive(Default)]
pub(super) struct Late {
    /// The settings the desk started with, while those saved were never read.
    base: Mutex<Option<Arc<Settings>>>,
    /// Whether the saved switcher inputs were never read.
    switchers: AtomicBool,
    /// Files that only a restart takes: another one in the place of the one this desk read,
    /// or settings with more channels than it runs.
    restart: Mutex<BTreeSet<&'static str>>,
}

impl Late {
    /// As the desk starts with the settings `now`; `without`: whether it did so without a
    /// file's content (not there, or not to be read).
    pub(super) fn new(now: Arc<Settings>, without: impl Fn(&str) -> bool) -> Late {
        Late {
            base: Mutex::new(without(DESK_FILE).then_some(now)),
            switchers: AtomicBool::new(without(SWITCHERS_FILE)),
            restart: Mutex::default(),
        }
    }

    /// Whether what `file` holds was never read by this desk.
    fn without(&self, file: &str) -> bool {
        match file {
            DESK_FILE => self.base.lock_ok().is_some(),
            _ => self.switchers.load(Ordering::Relaxed),
        }
    }
}

/// Another `file` came where there was none this desk had read, or in the place of its own:
/// `why`, with what happens to it. One this desk started without is taken when the disk it is
/// on came later; any other (put there by hand while the desk runs) when it starts again.
pub(super) fn found(sh: &Shared, file: &'static str, why: &str) -> String {
    if sh.late_settings.without(file)
        && sh
            .files
            .came_with_its_disk(sh.cfg.state_dir.as_deref(), file)
    {
        startup::again(why)
    } else {
        sh.late_settings.restart.lock_ok().insert(file);
        startup::at_restart(why)
    }
}

/// The tries, kept by the desk's saving and watching thread.
pub(super) struct Tries {
    waits: idn_common::backoff::Backoff,
    next: Option<Instant>,
    /// Said by the event as waited for.
    told: BTreeSet<&'static str>,
}

impl Tries {
    pub(super) fn new(cfg: &ConsoleConfig) -> Tries {
        let (first, most) = cfg.state_retry;
        Tries {
            waits: idn_common::backoff::Backoff::new(first, most),
            next: None,
            told: BTreeSet::new(),
        }
    }
}

/// One look: the files still unread told, and tried again when it is time.
pub(super) fn look(sh: &Shared, tries: &mut Tries) {
    let waiting: Vec<(&'static str, String)> = {
        let unread = sh.unread.lock_ok();
        FILES
            .iter()
            .filter_map(|f| Some((*f, unread.get(f)?.clone())))
            .collect()
    };
    if waiting.is_empty() {
        tries.next = None;
        tries.waits.reset();
        return;
    }
    let new: Vec<&(&'static str, String)> = waiting
        .iter()
        .filter(|(file, _)| !tries.told.contains(file))
        .collect();
    if let Some((_, why)) = new.first() {
        let files: Vec<&str> = new.iter().map(|(file, _)| *file).collect();
        let text = format!("{} couldn't be read: {why}", files.join(", "));
        let fields = json!({"files": files, "error": why});
        sh.events.emit("state_unread", "warning", &text, fields);
        tries.told.extend(waiting.iter().map(|(file, _)| *file));
    }
    match tries.next {
        Some(t) if Instant::now() < t => return,
        // (Just tried by the start.)
        None => {
            tries.next = Some(Instant::now() + tries.waits.next());
            return;
        }
        Some(_) => tries.next = Some(Instant::now() + tries.waits.next()),
    }
    let (mut taken, mut gone, mut kept) = (Vec::new(), Vec::new(), Vec::new());
    for (file, was) in waiting {
        if sh.late_settings.restart.lock_ok().contains(file) {
            continue;
        }
        let read = match file {
            DESK_FILE => take_desk(sh),
            _ => take_switchers(sh),
        };
        match read {
            Ok(stays) => {
                sh.unread.lock_ok().remove(file);
                tries.told.remove(file);
                match stays {
                    Some(stays) => {
                        taken.push(file);
                        kept.extend(stays.into_iter().map(|at| format!("{file}: {at}")));
                    }
                    None => gone.push(file),
                }
            }
            Err(why) => {
                let why = match sh.late_settings.restart.lock_ok().contains(file) {
                    true => startup::at_restart(&why),
                    false => startup::again(&why),
                };
                if why != was {
                    sh.unread.lock_ok().insert(file, why);
                    sh.version.bump();
                }
            }
        }
    }
    if !taken.is_empty() || !gone.is_empty() {
        tell(sh, &taken, &gone, &kept);
        sh.version.bump();
    }
}

/// Says that `files` are read now, and what was changed meanwhile and stays; and of `gone`,
/// which hold nothing to take any more, that the desk goes on as it is.
fn tell(sh: &Shared, files: &[&str], gone: &[&str], kept: &[String]) {
    let named = &kept[..kept.len().min(NAMED)];
    let mut text = match files {
        [] => String::new(),
        files => format!(
            "{} can be read now: what is saved there is in force",
            files.join(", ")
        ),
    };
    if !kept.is_empty() {
        let more = if kept.len() > NAMED { ", …" } else { "" };
        text = format!(
            "{text}, but for what was changed meanwhile: {}{more}",
            named.join(", ")
        );
    }
    if !gone.is_empty() {
        let and = if text.is_empty() { "" } else { "; " };
        text = format!(
            "{text}{and}{} holds nothing to take any more (not there, or damaged and set aside): \
             the desk goes on as it is",
            gone.join(", ")
        );
    }
    idn_open_protocol::log::log(&format!("mixer: {text}"));
    let fields = json!({
        "files": files, "gone": gone, "over": true, "kept": named, "kept_count": kept.len(),
    });
    sh.events.emit("state_unread", "ok", &text, fields);
}

/// The saved settings read and put in force: the values changed meanwhile, which stay. With
/// nothing there any more (or damaged: said, and set aside) the desk goes on as it is: `None`.
fn take_desk(sh: &Shared) -> Result<Option<Vec<String>>, String> {
    let Some(base) = sh.late_settings.base.lock_ok().clone() else {
        return Ok(Some(Vec::new()));
    };
    let dir = sh.cfg.state_dir.as_deref();
    let (n, outputs) = sh.said.shape();
    let channels = dir.map_or(Ok(None), kept_channels)?;
    sh.files.note(dir, DESK_FILE);
    let read = load_state(dir, DESK_FILE, |b| serde_json::from_slice(b).ok().map(Some))?;
    let Some(saved): Option<Settings> = read else {
        return Ok(None);
    };
    // (Taken by fewer channels, the others' settings would be cut off, and lost at the next
    // save.)
    if saved.channels.len() > n {
        let has = saved.channels.len();
        sh.late_settings.restart.lock_ok().insert(DESK_FILE);
        sh.channels_saved
            .store(channels.unwrap_or(0), Ordering::Relaxed);
        return Err(format!(
            "{DESK_FILE} has the settings of {has} channels, and this desk runs {n}"
        ));
    }
    let mut saved = saved.normalised(n, outputs);
    // (What the start asks for goes before what is saved, as at any start.)
    if sh
        .cfg
        .block
        .is_some_and(|b| crate::desk::BLOCKS.contains(&b))
    {
        saved.block = sh.said.block();
    }
    if let Some(a) = &sh.cfg.x32 {
        saved.x32.address = a.trim().to_owned();
    }
    let value = |s: &Settings| serde_json::to_value(s).map_err(|e| e.to_string());
    let (base, saved) = (value(&base)?, value(&saved)?);
    let mut kept = Vec::new();
    change_settings(sh, false, |s| {
        let now = value(s)?;
        let all = merged(Some(&base), Some(&now), Some(&saved), "", &mut kept);
        *s = serde_json::from_value(all.unwrap_or(now)).map_err(|e| e.to_string())?;
        Ok(())
    })?;
    *sh.late_settings.base.lock_ok() = None;
    sh.channels_saved
        .store(channels.unwrap_or(0), Ordering::Relaxed);
    {
        let mut name = sh.snapshot.lock_ok();
        if name.is_none() {
            *name = startup::snapshot_name(dir);
        }
    }
    sync_plugins(sh, true);
    Ok(Some(kept))
}

/// The saved switcher inputs read and taken: the outputs and feeds set meanwhile, which stay.
/// `None`: nothing is there any more.
fn take_switchers(sh: &Shared) -> Result<Option<Vec<String>>, String> {
    let _turn = sh.switchers_turn.lock_ok();
    let dir = sh.cfg.state_dir.as_deref();
    sh.files.note(dir, SWITCHERS_FILE);
    let read = load_state(dir, SWITCHERS_FILE, |b| {
        serde_json::from_slice(b).ok().map(Some)
    })?;
    let Some(saved): Option<crate::switchers::Saved> = read else {
        return Ok(None);
    };
    let mut kept = Vec::new();
    {
        let mut now = sh.switchers.lock_ok();
        *now = switchers_merged(&now, saved, &mut kept);
    }
    sh.late_settings.switchers.store(false, Ordering::Relaxed);
    Ok(Some(kept))
}

/// The switcher inputs `saved` with what the desk set since it started without them (`now`):
/// an output it brought in meanwhile stays on the inputs it has routes to, and a feed or the
/// switch set by hand stays.
fn switchers_merged(
    now: &crate::switchers::Saved,
    mut saved: crate::switchers::Saved,
    kept: &mut Vec<String>,
) -> crate::switchers::Saved {
    if !now.on && saved.on {
        saved.on = false;
        kept.push("on".into());
    }
    for (name, k) in &now.outputs {
        let was = saved.outputs.get(name);
        if was.is_some() && k.inputs.is_none() {
            continue;
        }
        if was.is_some_and(|w| w.inputs != k.inputs) {
            kept.push(format!("outputs.{name}"));
        }
        saved.outputs.insert(name.clone(), k.clone());
    }
    for (name, bus) in &now.feeds {
        let was = saved.feeds.insert(name.clone(), bus.clone());
        if was.is_some_and(|w| w != *bus) {
            kept.push(format!("feeds.{name}"));
        }
    }
    for (&i, tx) in &now.parked {
        saved.parked.insert(i, tx.clone());
    }
    saved
}

/// `saved` with what changed from `base` to `now`, value by value; the places of what stayed
/// as it is now, against the file, in `kept`. A list whose length differs is one value, and
/// so is a strip's `inserts` (a plugin's state goes with that plugin).
fn merged(
    base: Option<&Value>,
    now: Option<&Value>,
    saved: Option<&Value>,
    at: &str,
    kept: &mut Vec<String>,
) -> Option<Value> {
    if now == base || now == saved {
        return saved.cloned();
    }
    match (base, now, saved) {
        (Some(Value::Object(b)), Some(Value::Object(n)), Some(Value::Object(s))) => {
            let keys: BTreeSet<&String> = n.keys().chain(s.keys()).collect();
            let mut all = Map::new();
            for k in keys {
                let at = if at.is_empty() {
                    k.clone()
                } else {
                    format!("{at}.{k}")
                };
                if let Some(v) = merged(b.get(k), n.get(k), s.get(k), &at, kept) {
                    all.insert(k.clone(), v);
                }
            }
            Some(Value::Object(all))
        }
        (Some(Value::Array(b)), Some(Value::Array(n)), Some(Value::Array(s)))
            if b.len() == n.len() && n.len() == s.len() && !at.ends_with("inserts") =>
        {
            let each = (0..n.len()).filter_map(|i| {
                let at = format!("{at}[{i}]");
                merged(Some(&b[i]), Some(&n[i]), Some(&s[i]), &at, kept)
            });
            Some(Value::Array(each.collect()))
        }
        // (Placed by its route as the desk started without knowing that it was parked.)
        _ if at.ends_with(".shown") && saved.is_some_and(|v| !v.is_null()) => saved.cloned(),
        _ => {
            kept.push(at.to_owned());
            now.cloned()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn console(dir: &std::path::Path) -> Console {
        Console::start(ConsoleConfig {
            name: "Late settings test".into(),
            channels: 4,
            mdns: Some(false),
            state_dir: Some(dir.to_owned()),
            state_retry: (Duration::from_millis(100), Duration::from_millis(300)),
            ..Default::default()
        })
        .unwrap()
    }

    /// What nobody touched comes from the file; what was changed stays and is named; a list
    /// of another length, and a strip's plugins, are one value.
    #[test]
    fn untouched_values_come_from_the_file() {
        let base = json!({"a": 1, "b": {"c": 1, "d": 1}, "l": [1, 2], "inserts": [{"p": 1, "s": 1}],
                          "m": []});
        let now = json!({"a": 1, "b": {"c": 2, "d": 1}, "l": [1, 5], "inserts": [{"p": 1, "s": 2}],
                         "m": [], "new": 1});
        let saved = json!({"a": 9, "b": {"c": 8, "d": 7}, "l": [3, 4], "inserts": [{"p": 9, "s": 9}],
                           "m": [1]});
        let mut kept = Vec::new();
        let all = merged(Some(&base), Some(&now), Some(&saved), "", &mut kept).unwrap();
        assert_eq!(
            all,
            json!({"a": 9, "b": {"c": 2, "d": 7}, "l": [3, 5], "inserts": [{"p": 1, "s": 2}],
                   "m": [1], "new": 1})
        );
        assert_eq!(kept, ["b.c", "inserts", "l[1]", "new"]);
        // A channel placed by its route is parked again when it was saved so.
        let mut kept = Vec::new();
        let ch = |v: Value| json!({ "x": { "shown": v } });
        let (base, now, saved) = (ch(Value::Null), ch(json!(true)), ch(json!(false)));
        let all = merged(Some(&base), Some(&now), Some(&saved), "", &mut kept);
        assert_eq!((all, kept.len()), (Some(saved), 0));
    }

    /// An output brought in meanwhile stays on its inputs; one taken off by hand in the file
    /// and not here now stays off.
    #[test]
    fn switchers_known_before_come_back() {
        use crate::switchers::{Known, Saved};
        let known = |inputs| Known {
            inputs,
            seen: 1,
            confirmed: false,
            takes_feed: false,
        };
        let mut saved = Saved::default();
        saved.outputs.insert("A".into(), known(None));
        saved.outputs.insert("B".into(), known(Some([2, 3])));
        saved.feeds.insert("A".into(), "aux:1".into());
        let mut now = Saved::default();
        now.outputs.insert("B".into(), known(Some([6, 7])));
        now.outputs.insert("C".into(), known(Some([4, 5])));
        let mut kept = Vec::new();
        let all = switchers_merged(&now, saved, &mut kept);
        assert_eq!(kept, ["outputs.B"]);
        assert_eq!(all.outputs["A"].inputs, None);
        assert_eq!(all.outputs["B"].inputs, Some([6, 7]));
        assert_eq!(all.outputs["C"].inputs, Some([4, 5]));
        assert_eq!(all.feeds["A"], "aux:1");
    }

    /// The desk's settings that couldn't be read at the start are a problem and an event, and
    /// come into force once they can be, but for what was changed meanwhile, which the event
    /// names; then they are saved as they are.
    #[test]
    fn settings_read_later_are_taken_without_a_restart() {
        let dir = idn_common::testing::TempDir::new("mixer-late-settings");
        let c = console(&dir);
        c.command("channel", &json!({"n": 1, "fader": -12.0, "mute": true}))
            .unwrap();
        c.command("channel", &json!({"n": 2, "name": "Choir"}))
            .unwrap();
        drop(c);
        let (file, kept) = (dir.join(DESK_FILE), dir.join("kept"));
        std::fs::rename(&file, &kept).unwrap();
        std::fs::create_dir(&file).unwrap();

        let c = console(&dir);
        assert!(!c.settings().channels[0].mute);
        c.command("channel", &json!({"n": 1, "fader": -3.0}))
            .unwrap();
        let events = || {
            let all = c.shared.events.newest(100).into_iter();
            all.filter(|e| e["event"] == "state_unread")
                .collect::<Vec<Value>>()
        };
        let problem = || c.problems().iter().any(|p| p["file"] == DESK_FILE);
        let within = Duration::from_secs(20);
        assert!(idn_common::testing::wait_until(within, || events().len() == 1));
        assert!(problem() && file.is_dir());

        std::fs::remove_dir(&file).unwrap();
        std::fs::rename(&kept, &file).unwrap();
        assert!(idn_common::testing::wait_until(within, || !problem()));
        let s = c.settings();
        assert!(s.channels[0].mute);
        assert_eq!(s.channels[0].fader, -3.0);
        assert_eq!(s.channels[1].name, "Choir");
        assert!(idn_common::testing::wait_until(within, || events().len() == 2));
        // (The newest first.)
        let over = &events()[0];
        assert_eq!(over["over"], true, "{over}");
        assert_eq!(
            over["kept"],
            json!(["desk.json: channels[0].fader"]),
            "{over}"
        );
        drop(c);
        let saved: Settings = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert!(saved.channels[0].mute);
        assert_eq!(saved.channels[0].fader, -3.0);
    }
}
