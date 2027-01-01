//! What comes back by itself after a crash: what was on air (`on-air.json`: program, preview,
//! fade to black, the mixes' buses) and the streams and recordings that ran
//! (`running.json`). Both files are there only while there is something to bring back, and
//! say again every [`SAY_AGAIN`] that the switcher runs. A stop somebody asked for removes
//! them, first of all: a file found at the start is the mark of a run that didn't end so. One
//! nobody asked for (whoever ran the switcher ended, or was started again) leaves them, as a
//! crash does ([`Back::signalled`]). A restart the switcher makes itself (a new format) hands
//! on what is on air in the same file, marked `restart`. What doesn't come back by itself
//! (it is turned off, or was too long ago) is listed for the host ([`was_running`]), and stays
//! in the files beside what is there now, for a run that crashes too.

mod was_running;

use super::*;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
pub(super) use was_running::{OFF, TOO_LONG_AGO, TOO_OFTEN, more_than_mixes, offered_for};
use was_running::{Offer, Since, with_offered};

/// What is on air, by uid.
pub(super) const ON_AIR_FILE: &str = "on-air.json";
/// The streams and recordings that run, their addresses whole: this account's only.
pub(super) const RUNNING_FILE: &str = "running.json";

/// The files' form; one of another is passed over.
const FORM: u64 = 1;
/// What a file says besides what it keeps.
const ABOUT: [&str; 4] = ["v", "at", "returns", "restart"];
/// Where a file has what was offered to the host.
const OFFERED: &str = "offered";
/// How often a file says again that the switcher runs: how old a crash is, is counted from
/// there. One from further ahead than this wasn't written by the clock as it is now.
const SAY_AGAIN: Duration = Duration::from_secs(30);
/// A run this long isn't one that ended soon after its start.
const SETTLED: Duration = Duration::from_secs(60);
/// After this many starts in a row that brought something back and ended before
/// [`SETTLED`], the next one doesn't: what comes back may be what ends it.
const MOST_RETURNS: u64 = 3;
/// How often one that couldn't be started again is tried, and looked at.
const TRY_AGAIN: Duration = Duration::from_secs(10);
const LOOK_EVERY: Duration = Duration::from_secs(1);
/// How long the host is offered what doesn't come back, and what it asked for is tried, where
/// nothing comes back by itself (no limit of its own then).
const OFFERED_FOR: Duration = Duration::from_secs(600);

/// What the last run left in one of the files.
#[derive(Debug, PartialEq)]
pub(super) enum Last {
    /// Nothing to bring back: it was stopped, or had nothing (or nothing is to come back).
    Nothing,
    /// It wasn't stopped, but ended too long ago: so many seconds.
    TooOld(u64),
    /// It didn't end deliberately, nor did the ones before it, soon after their start.
    TooOften,
    /// It didn't end deliberately.
    Crash(Value),
    /// It restarted itself.
    Restart(Value),
}

/// One of the files, and what this run has written in it.
pub(super) struct Kept {
    file: &'static str,
    /// (Held while the file is looked at and written: an older look never goes over a newer
    /// one, nor one over the end.)
    now: Mutex<KeptNow>,
}

#[derive(Default)]
struct KeptNow {
    written: Option<Value>,
    /// When (Unix seconds).
    at: u64,
    /// The starts in a row that brought it back, this one too.
    returns: u64,
    /// The run ends: nothing more is written.
    ended: bool,
    /// What the last run left is from a time still to come: this computer's clock isn't set
    /// (its battery is empty, and no time server has answered yet).
    ahead: bool,
    /// What the last run left, whether it comes back or not ([`Kept::left`]).
    left: Option<Left>,
    /// What the last run offered to the host already ([`Kept::offered`]).
    offered: Value,
}

/// What the last run left in a file, and when it last said that it ran (Unix seconds;
/// `None`: at a time still to come, so it isn't known).
pub(super) type Left = (Value, Option<u64>);

impl Kept {
    fn new(file: &'static str) -> Kept {
        Kept {
            file,
            now: Mutex::default(),
        }
    }

    /// What the last run left, read at the start, `now` in Unix seconds: from a crash no
    /// longer than `crash_within` ago (zero: never), or a restart no longer than
    /// `restart_within`. How old one from a time still to come is, isn't known: it is brought
    /// back ([`clock_unset`](Self::clock_unset)). It stays in the file, for a start that
    /// crashes too.
    pub(super) fn take(
        &self,
        store: &store::Store,
        now: u64,
        restart_within: Duration,
        crash_within: Duration,
    ) -> Last {
        let mut kept = self.now.lock_ok();
        // (A damaged one is set aside and said in the log.)
        let Some(mut doc) = store.value(self.file) else {
            return Last::Nothing;
        };
        let Some(at) = said_at(&doc) else {
            self.remove(store);
            return Last::Nothing;
        };
        let offered = doc.as_object_mut().and_then(|m| m.remove(OFFERED));
        kept.offered = offered.clone().unwrap_or_default();
        let there = kept_in(&doc);
        if there.as_object().is_none_or(serde_json::Map::is_empty) {
            // (Nothing but what is offered: the file stays as it is until the next save, which
            // writes it anew or removes it.)
            kept.written = Some(Value::Null);
            kept.at = at;
            return Last::Nothing;
        }
        kept.left = Some((there, (!is_ahead(at, now)).then_some(at)));
        let last = left_in(&doc, now, restart_within, crash_within);
        let (what, returns) = match &last {
            Last::Crash(what) => (what, doc["returns"].as_u64().unwrap_or(0) + 1),
            Last::Restart(what) => (what, 0),
            // (Not removed here: only the next save has it among what is offered. A run that
            // ended between the two left nothing of it. That save writes the file anew, or
            // removes it.)
            Last::Nothing | Last::TooOld(_) | Last::TooOften => {
                kept.written = Some(Value::Null);
                kept.at = at;
                return last;
            }
        };
        // (When it was last said stays: this start may not get far.)
        kept.returns = returns;
        kept.ahead = is_ahead(at, now);
        if let Some(what) = with_offered(Some(what.clone()), offered)
            && store.keep(self.file, &whole(&what, at, returns))
        {
            kept.written = Some(what);
            kept.at = at;
        }
        last
    }

    /// What the last run left as [`take`](Self::take) read it, also when it doesn't come back;
    /// once.
    pub(super) fn left(&self) -> Option<Left> {
        self.now.lock_ok().left.take()
    }

    /// What the last run offered to the host already, as [`take`](Self::take) read it; once.
    pub(super) fn offered(&self) -> Value {
        self.now.lock_ok().offered.take()
    }

    /// Keeps `what` there is now (`None`: nothing, and no file), if it isn't as written or
    /// was last said [`SAY_AGAIN`] ago; `up`: how long this run is there.
    pub(super) fn save(
        &self,
        store: &store::Store,
        now: u64,
        up: Duration,
        what: impl FnOnce() -> Option<Value>,
    ) {
        let mut kept = self.now.lock_ok();
        if kept.ended {
            return;
        }
        let Some(what) = what() else {
            // (A save that failed is over too, with nothing to keep: no problem any more.)
            let failed = store.why_unsaved(self.file).is_some();
            if (kept.written.is_some() || failed) && (!failed || store.keep(self.file, &json!({})))
            {
                self.remove(store);
                kept.written = None;
            }
            return;
        };
        if kept.written.as_ref() == Some(&what) && now.abs_diff(kept.at) < SAY_AGAIN.as_secs() {
            return;
        }
        if up >= SETTLED {
            kept.returns = 0;
        }
        if store.keep(self.file, &whole(&what, now, kept.returns)) {
            kept.written = Some(what);
            kept.at = now;
        }
    }

    /// The run ends deliberately: the file goes, and none is written any more.
    pub(super) fn end(&self, store: &store::Store) {
        let mut kept = self.now.lock_ok();
        if !std::mem::replace(&mut kept.ended, true) {
            self.remove(store);
        }
    }

    /// The run ends, and nobody asked for that: the file stays as it is, and none is written
    /// any more (nothing of what ends now ended by itself).
    fn leave(&self) {
        self.now.lock_ok().ended = true;
    }

    /// Whether what came back was from a time still to come ([`take`](Self::take)).
    fn clock_unset(&self) -> bool {
        self.now.lock_ok().ahead
    }

    /// The run ends to start again at once: `what` is there for that start.
    pub(super) fn hand_on(&self, store: &store::Store, now: u64, what: Option<Value>) {
        let mut kept = self.now.lock_ok();
        if std::mem::replace(&mut kept.ended, true) {
            return;
        }
        match what {
            Some(what) => {
                let mut doc = whole(&what, now, 0);
                doc["restart"] = json!(true);
                store.keep(self.file, &doc);
            }
            None => self.remove(store),
        }
    }

    fn remove(&self, store: &store::Store) {
        if let Err(e) = store.remove(self.file)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            idn_open_protocol::log::log(&format!("switcher: {}: {e}", self.file));
        }
    }
}

/// `what` (an object) as its file has it.
fn whole(what: &Value, at: u64, returns: u64) -> Value {
    let mut doc = what.clone();
    doc["v"] = json!(FORM);
    doc["at"] = json!(at);
    doc["returns"] = json!(returns);
    doc
}

/// Whether `at` is still to come at `now`, by more than a clock is put right in passing.
fn is_ahead(at: u64, now: u64) -> bool {
    at.saturating_sub(now) > SAY_AGAIN.as_secs()
}

/// Why what ended `ago` seconds ago doesn't come back, for people.
pub(super) fn too_long_ago(ago: u64) -> String {
    let ago = match ago {
        0..120 => format!("{ago} s"),
        120..7200 => format!("{} min", ago / 60),
        7200..172_800 => format!("{} h", ago / 3600),
        _ => format!("{} days", ago / 86_400),
    };
    format!("the switcher ended {ago} ago by this computer's clock, too long for that")
}

/// When the file `doc` last said that the switcher ran; `None`: it is of another form.
fn said_at(doc: &Value) -> Option<u64> {
    let known = doc["v"].is_null() || doc["v"] == FORM;
    doc["at"].as_u64().filter(|_| known)
}

/// What the file `doc` keeps, without what it says besides.
fn kept_in(doc: &Value) -> Value {
    let mut what = doc.clone();
    if let Some(m) = what.as_object_mut() {
        for k in ABOUT {
            m.remove(k);
        }
    }
    what
}

/// What the file `doc` brings back at `now` ([`Kept::take`]).
fn left_in(doc: &Value, now: u64, restart_within: Duration, crash_within: Duration) -> Last {
    let Some(at) = said_at(doc) else {
        return Last::Nothing;
    };
    let restart = doc["restart"] == true;
    let within = if restart {
        restart_within
    } else {
        crash_within
    };
    if !restart && within.is_zero() {
        return Last::Nothing;
    }
    // (Zero for one still to come.)
    let ago = now.saturating_sub(at);
    if ago > within.as_secs() {
        return Last::TooOld(ago);
    }
    if restart {
        Last::Restart(kept_in(doc))
    } else if doc["returns"].as_u64().unwrap_or(0) >= MOST_RETURNS {
        Last::TooOften
    } else {
        Last::Crash(kept_in(doc))
    }
}

/// A stream or recording that runs, as [`RUNNING_FILE`] has it: the command that starts it,
/// its body with what has another number in the next run named by itself (`mix` its name,
/// `tracks` and `input` uids), and the saved destination it is of.
struct Started {
    item: Value,
    /// Its recording as sent, and its backup.
    recording: Option<u64>,
    backup: Option<u64>,
}

impl Started {
    /// As it runs now: `on`, those that run and whether each is paused.
    fn to_keep(&self, id: u64, on: &BTreeMap<u64, bool>) -> Value {
        let mut item = self.item.clone();
        if on.get(&id) == Some(&true) {
            item["paused"] = json!(true);
        }
        match self.recording.map(|r| on.get(&r)) {
            Some(None) => without(&mut item, &["record"]),
            Some(Some(true)) => item["recording_paused"] = json!(true),
            _ => {}
        }
        if self.backup.is_some_and(|b| !on.contains_key(&b)) {
            without(&mut item, &["backup", "backup_via"]);
        }
        item
    }
}

/// `item`'s body without `keys`.
fn without(item: &mut Value, keys: &[&str]) {
    if let Some(body) = item["body"].as_object_mut() {
        for k in keys {
            body.remove(*k);
        }
    }
}

/// One that ran as the last run ended, still to be started again.
struct Waiting {
    /// What the commands and problems call it, in this run.
    id: u64,
    item: Value,
    /// When it is tried again; `None`: it wasn't yet.
    next: Option<Instant>,
    /// Why it couldn't be, the last time.
    error: Option<String>,
    /// When the host asked for it (`put_back`): it is started with the setting `start_again`
    /// off too, and tried for as long from then on. `None`: it comes back by itself.
    asked: Option<Instant>,
}

#[derive(Default)]
struct Runs {
    started: BTreeMap<u64, Started>,
    waiting: Vec<Waiting>,
    /// What isn't brought back by itself.
    offer: Offer,
    /// The last [`Waiting::id`] given (what is offered is numbered with them).
    last_id: u64,
}

/// The two files, and what of [`RUNNING_FILE`] runs or waits.
pub(super) struct Back {
    store: Arc<store::Store>,
    pub(super) air: Kept,
    running: Kept,
    runs: Mutex<Runs>,
    since: Instant,
    /// The start came to its end ([`began`](Self::began)).
    begun: AtomicBool,
    /// A signal to end ([`signalled`](Self::signalled)), taken before the recordings are
    /// finished: whoever stops the program may not wait for them. (Made before the engine and
    /// the streams: their own hooks run after it.)
    _on_signal: idn_open_protocol::shutdown::Registration,
}

impl Back {
    pub(super) fn new(store: Arc<store::Store>) -> Arc<Back> {
        Arc::new_cyclic(|back: &std::sync::Weak<Back>| {
            let back = back.clone();
            Back {
                store,
                air: Kept::new(ON_AIR_FILE),
                running: Kept::new(RUNNING_FILE),
                runs: Mutex::default(),
                since: Instant::now(),
                begun: AtomicBool::new(false),
                _on_signal: idn_open_protocol::shutdown::register(move || {
                    if let Some(back) = back.upgrade() {
                        back.signalled(idn_common::supervisor::stop_was_asked());
                    }
                }),
            }
        })
    }

    /// The service has started: dropped from now on, it was stopped. (A start that fails
    /// leaves the files to the next one.)
    pub(super) fn began(&self) {
        self.begun.store(true, Ordering::Relaxed);
    }

    /// The switcher is stopped deliberately: nothing comes back at the next start.
    pub(super) fn end(&self) {
        self.air.end(&self.store);
        self.running.end(&self.store);
    }

    /// The program is told to end by a signal: `asked`, somebody wants the switcher stopped.
    /// Else whoever ran it ended, or ends to start again (the session's agent crashed, or is
    /// updated): what runs now comes back at the next start, as after a crash, whatever is
    /// closed from here on.
    fn signalled(&self, asked: bool) {
        if asked {
            return self.end();
        }
        idn_open_protocol::log::log(
            "switcher: ended with the program that ran it, not stopped: what is on air and what runs comes back at the next start",
        );
        self.air.leave();
        self.running.leave();
    }

    /// The streams and recordings are ended deliberately, before a restart; those offered to
    /// the host still are after it.
    pub(super) fn end_running(&self) {
        let now = idn_common::epoch::secs();
        let offered = self.runs.lock_ok().offer.runs_to_keep(now, self.up());
        let what = with_offered(None, offered);
        self.running.hand_on(&self.store, now, what);
    }

    /// The switcher starts again at once: what is `on_air` is there for that start, and what
    /// is offered to the host.
    pub(super) fn hand_on_air(&self, on_air: Option<Value>) {
        let now = idn_common::epoch::secs();
        let offered = self.runs.lock_ok().offer.air_to_keep(now, self.up());
        let what = with_offered(on_air, offered);
        self.air.hand_on(&self.store, now, what);
    }

    fn up(&self) -> Duration {
        self.since.elapsed()
    }
}

impl Drop for Back {
    fn drop(&mut self) {
        if self.begun.load(Ordering::Relaxed) && !std::thread::panicking() {
            self.end();
        }
    }
}

impl Service {
    /// Keeps what is on air in `st`, the state to keep, and what is offered to the host.
    pub(super) fn save_on_air(&self, st: &Value) {
        let (now, up) = (idn_common::epoch::secs(), self.back.up());
        let on = super::kept_program::on_air(st);
        self.on_air_by_hand(on.as_ref());
        let what = || {
            let offered = self.back.runs.lock_ok().offer.air_to_keep(now, up);
            with_offered(on, offered)
        };
        self.back.air.save(&self.store, now, up, what);
    }

    /// Keeps which streams and recordings run now.
    pub(super) fn save_running(&self) {
        let (now, up) = (idn_common::epoch::secs(), self.back.up());
        let what = || self.running_to_keep();
        self.back.running.save(&self.store, now, up, what);
    }

    /// Those that run, then those still to be started again, and apart those offered to the
    /// host; one that ended or failed isn't among them.
    fn running_to_keep(&self) -> Option<Value> {
        let mut runs = self.back.runs.lock_ok();
        // (Looked at with the list held: one started and noted between the two would be
        // taken for one that ended. The streams' own locks are taken after this one, never
        // before it.)
        let on = self.streams.running();
        runs.started.retain(|id, _| on.contains_key(id));
        let started = runs.started.iter().map(|(id, s)| s.to_keep(*id, &on));
        let mut items: Vec<Value> = started.collect();
        items.extend(runs.waiting.iter().map(|w| w.item.clone()));
        let what = (!items.is_empty()).then(|| json!({ "items": items }));
        let now = idn_common::epoch::secs();
        let offered = runs.offer.runs_to_keep(now, self.back.up());
        with_offered(what, offered)
    }

    /// The stream or recording that `cmd` (`stream_add`, `iso_add`) started with the body
    /// `v`, and answered `reply` to, is kept as one that runs; `saved`: the saved destination
    /// it is of. One that waited to be started again and has its place taken by this one is let
    /// go, or no longer offered to the host if it was that. (Called with
    /// [`Service::starting`] held.)
    pub(super) fn note_started(&self, cmd: &str, v: &Value, reply: &Value, saved: Option<&str>) {
        let item = self.item_of(cmd, v, saved);
        let (replaced, was_offered) = {
            let mut runs = self.back.runs.lock_ok();
            let replaced = runs.replaced_by(&item);
            runs.note(item, reply);
            replaced
        };
        self.save_running();
        if was_offered {
            self.show_changed();
        }
        if let Some(w) = replaced {
            self.tell_let_go(&w, "another was started in its place");
        }
    }

    /// `start_again_cancel {waiting}`: the stream or recording that waits under that number
    /// (its problem's `waiting`) isn't started again; the others still are.
    pub(super) fn cancel_start_again(&self, v: &Value) -> Result<Value, String> {
        let id = v["waiting"]
            .as_u64()
            .ok_or("waiting: a number (the problem start_again_failed has it)")?;
        let gone = {
            // (Not while it is just being started: it runs then, or it doesn't.)
            let _starting = self.starting.lock_ok();
            let mut runs = self.back.runs.lock_ok();
            runs.let_go(id)
        };
        let w = gone.ok_or_else(|| format!("nothing waits to be started again as {id}"))?;
        self.save_running();
        self.tell_let_go(&w, "it was let go");
        Ok(json!({}))
    }

    /// The stream or recording `id` was removed by a command.
    pub(super) fn note_removed(&self, id: u64) {
        {
            let mut runs = self.back.runs.lock_ok();
            runs.started.remove(&id);
            // (A stream's recording or backup alone: the stream goes on without it. Its end
            // may take a moment, in which it is still listed.)
            for s in runs.started.values_mut() {
                if s.recording == Some(id) {
                    s.recording = None;
                    without(&mut s.item, &["record"]);
                }
                if s.backup == Some(id) {
                    s.backup = None;
                    without(&mut s.item, &["backup", "backup_via"]);
                }
            }
        }
        self.save_running();
    }

    fn item_of(&self, cmd: &str, v: &Value, saved: Option<&str>) -> Value {
        let mut item = json!({"cmd": cmd, "body": v});
        let uid = |id: &Value| {
            let id = id.as_u64().and_then(|id| u32::try_from(id).ok())?;
            self.sw.uid_of(id)
        };
        if let Some(mix) = v["mix"].as_u64() {
            let mixes = self.sw.mix_names();
            let name = mixes.into_iter().find(|(id, _)| u64::from(*id) == mix);
            item["mix"] = json!(name.map(|(_, name)| name));
            without(&mut item, &["mix"]);
        }
        if let Some(tracks) = v["tracks"].as_array().filter(|t| !t.is_empty()) {
            item["tracks"] = json!(tracks.iter().filter_map(&uid).collect::<Vec<_>>());
            without(&mut item, &["tracks"]);
        }
        if cmd == "iso_add" {
            item["input"] = json!(uid(&v["input"]));
            without(&mut item, &["input"]);
        }
        if let Some(saved) = saved {
            item["saved"] = json!(saved);
        }
        item
    }

    /// The body that starts the kept `item` in this run.
    fn body_of(&self, item: &Value) -> Result<Value, String> {
        let input = |uid: &Value| -> Result<u32, String> {
            let id = uid.as_str().and_then(|uid| self.sw.input_by_uid(uid));
            let id = id.ok_or("its input isn't here")?;
            // (Begun without it, the recording would have no picture.)
            if self.unrestored.lock_ok().iter().any(|u| u.id == id) {
                return Err("its input isn't here yet".into());
            }
            Ok(id)
        };
        let mut body = item["body"].clone();
        if let Some(name) = item["mix"].as_str() {
            let mixes = self.sw.mix_names();
            let mix = mixes.iter().find(|(_, n)| n == name);
            let (id, _) = mix.ok_or_else(|| format!("the mix {name} isn't here"))?;
            body["mix"] = json!(id);
        }
        if let Some(tracks) = item["tracks"].as_array() {
            let ids: Result<Vec<u32>, String> = tracks.iter().map(input).collect();
            body["tracks"] = json!(ids?);
        }
        if item["cmd"] == "iso_add" {
            body["input"] = json!(input(&item["input"])?);
        }
        Ok(body)
    }

    /// Reads which streams and recordings ran as the last run crashed, no longer than
    /// `within` ago: [`keep_starting_again`](Self::keep_starting_again) starts them. With the
    /// setting `start_again` off, or when they ran too long ago, they are offered to the host;
    /// so are those the last run offered, never started by themselves.
    pub(super) fn restore_running(&self, within: Duration) {
        let now = idn_common::epoch::secs();
        let last = self.back.running.take(&self.store, now, within, within);
        let offered = self.back.running.offered();
        self.offer_runs_again(&offered, now, offered_for(within));
        let Some((what, at)) = self.back.running.left() else {
            self.save_running();
            return;
        };
        let on = self.starts_again();
        // Why they aren't started, if they aren't.
        let why = match last {
            Last::TooOften => {
                let why = "the switcher ended again soon after each of its last starts";
                self.tell_none_started("error", why);
                Some(if on { TOO_OFTEN } else { OFF })
            }
            Last::TooOld(ago) if on => {
                self.tell_none_started("info", &too_long_ago(ago));
                Some(TOO_LONG_AGO)
            }
            Last::Crash(_) | Last::Restart(_) if on => None,
            _ => Some(OFF),
        };
        let known = |i: &&Value| {
            (i["cmd"] == "stream_add" || i["cmd"] == "iso_add") && i["body"].is_object()
        };
        let items = what["items"].as_array().into_iter().flatten();
        let mut items: Vec<Value> = items.filter(known).cloned().collect();
        // (The streams first, those recorded too after the others: a disk slow to answer
        // holds up none.)
        let given = |i: &Value, k: &str| i["body"][k].as_str().is_some_and(|s| !s.is_empty());
        items.sort_by_key(|i| (!given(i, "url"), given(i, "record")));
        {
            let mut runs = self.back.runs.lock_ok();
            for mut item in items {
                // (One that only waited in the last run says itself when it ran.)
                if let Some(at) = at.filter(|_| item["ran_at"].is_null()) {
                    item["ran_at"] = json!(at);
                }
                match why {
                    None => _ = runs.wait(item),
                    Some(why) => runs.offer_one(item, why, Since::now(now)),
                }
            }
        }
        self.save_running();
    }

    /// Says that none of the streams and recordings that ran is started again, and why.
    fn tell_none_started(&self, level: &str, why: &str) {
        let text = format!("the streams and recordings that ran aren't started again: {why}");
        idn_open_protocol::log::log(&format!("switcher: {text}"));
        let fields = json!({"error": why, "gave_up": true});
        self.events.emit("start_again_failed", level, &text, fields);
    }

    /// Says that this computer's clock isn't set, when what the last run left is from a time
    /// still to come: how old it is isn't known, and it was brought back.
    pub(super) fn tell_clock(&self) {
        if !self.back.air.clock_unset() && !self.back.running.clock_unset() {
            return;
        }
        let text = "this computer's clock isn't set: the switcher last ran at a time still to \
                    come, so how long ago isn't known; what was on air and what ran is taken as \
                    if it had ended just now";
        idn_open_protocol::log::log(&format!("switcher: {text}"));
        self.events
            .emit("clock_not_set", "warning", text, json!({}));
    }

    /// Starts those again, on a thread of its own that ends once none waits and none is
    /// offered to the host: a disk may have to be waited for. One that can't be is tried again
    /// until `within` has passed since the start.
    pub(super) fn keep_starting_again(self: &Arc<Self>, within: Duration) -> std::io::Result<()> {
        if self.back.runs.lock_ok().none_left() {
            return Ok(());
        }
        let what = "the starting again of the switcher's streams and recordings";
        self.keep_thread(
            "idn-switcher-again",
            "start_again",
            what,
            move |service, rounds| {
                while let Some(api) = service.upgrade() {
                    if api.is_closing() || !api.start_again(Instant::now(), within) {
                        return;
                    }
                    rounds.done();
                    drop(api);
                    std::thread::sleep(LOOK_EVERY);
                }
            },
        )
    }

    /// One look at those that wait: the ones due are tried, each told. Whether some wait
    /// still, or are offered (which ends after as long).
    fn start_again(&self, now: Instant, within: Duration) -> bool {
        if !self.starts_again() {
            let dropped = {
                let mut runs = self.back.runs.lock_ok();
                let before = runs.waiting.len();
                runs.waiting.retain(|w| w.asked.is_some());
                runs.waiting.len() != before
            };
            if dropped {
                self.save_running();
                self.show_changed();
            }
        }
        loop {
            let due = {
                let mut runs = self.back.runs.lock_ok();
                let mut all = runs.waiting.iter_mut();
                let due = all.find(|w| w.next.is_none_or(|t| now >= t));
                due.map(|w| {
                    // (Set first: a panic in this try doesn't bring the next one on.)
                    w.next = Some(now + TRY_AGAIN);
                    (w.id, w.item.clone())
                })
            };
            let Some((id, item)) = due.filter(|_| !self.is_closing()) else {
                break;
            };
            match self.start_item(id, &item) {
                Ok((reply, had_failed)) => {
                    self.save_running();
                    if let Some(reply) = &reply {
                        self.tell_started(&item, reply);
                    }
                    if had_failed {
                        self.tell_failed(id, &item, None, false);
                    }
                }
                Err(e) => {
                    // (Let go meanwhile: nothing to say.)
                    let new = {
                        let mut runs = self.back.runs.lock_ok();
                        let w = runs.waiting.iter_mut().find(|w| w.id == id);
                        w.is_some_and(|w| w.error.replace(e.clone()).as_ref() != Some(&e))
                    };
                    if new {
                        self.tell_failed(id, &item, Some(&e), false);
                    }
                }
            }
        }
        let up = now.duration_since(self.back.since);
        let limit = offered_for(within);
        let (over, offer_over) = {
            let mut runs = self.back.runs.lock_ok();
            let (over, left): (Vec<Waiting>, Vec<Waiting>) = std::mem::take(&mut runs.waiting)
                .into_iter()
                .partition(|w| match w.asked {
                    Some(asked) => now.duration_since(asked) >= limit,
                    None => up >= within,
                });
            runs.waiting = left;
            (over, runs.offer.end_old(up, limit))
        };
        for w in &over {
            let why = w.error.as_deref().or(Some("no time left"));
            self.tell_failed(w.id, &w.item, why, true);
        }
        if !over.is_empty() {
            self.save_running();
        }
        if offer_over {
            self.save_offered();
            self.show_changed();
        }
        !self.back.runs.lock_ok().none_left()
    }

    /// The setting `start_again`.
    fn starts_again(&self) -> bool {
        self.streams.settings.lock_ok().start_again
    }

    /// Starts the kept `item`, which waits as `id`: the command's answer (`None`: it runs
    /// already, started by hand meanwhile, or was let go), and whether it had been told as one
    /// that couldn't be. It waits no more then.
    fn start_item(&self, id: u64, item: &Value) -> Result<(Option<Value>, bool), String> {
        let saved = item["saved"].as_str();
        let cmd = match item["cmd"] == "iso_add" {
            true => "iso_add",
            false => "stream_add",
        };
        let runs_already = || {
            let url = item["body"]["url"].as_str();
            self.streams.is_running(saved.unwrap_or(""), url)
        };
        let let_go = || {
            let gone = self.back.runs.lock_ok().let_go(id);
            gone.is_some_and(|w| w.error.is_some())
        };
        if runs_already() {
            return Ok((None, let_go()));
        }
        // (With nothing held: a disk may take seconds to answer, or never do, and what is
        // started by hand waits for `starting`.)
        let file = {
            let body = self.body_of(item)?;
            let file = self.streams.file_for(&self.sw, cmd, &body);
            // (An error can quote the address it was given: not its key.)
            file.map_err(|e| hide_in_text(&e, &body))?
        };
        let _starting = self.starting.lock_ok();
        if runs_already() {
            return Ok((None, let_go()));
        }
        // (While the disk was looked at: let go, or its place taken; or the switcher ends.)
        let asked = {
            let runs = self.back.runs.lock_ok();
            let w = runs.waiting.iter().find(|w| w.id == id);
            w.map(|w| w.asked.is_some())
        };
        let goes_on = asked.is_some_and(|asked| asked || self.starts_again());
        if !goes_on || self.is_closing() {
            return Ok((None, false));
        }
        // (Anew: a mix made again meanwhile has another number.)
        let body = self.body_of(item)?;
        let reply = match cmd {
            "iso_add" => self.streams.iso_add(&self.sw, &body, file),
            _ => self.streams.add(&self.sw, &body, file),
        }
        .map_err(|e| hide_in_text(&e, &body))?;
        let started = reply["id"].as_u64();
        if let (Some(started), Some(saved)) = (started, saved) {
            let mut all = self.streams.saved.lock_ok();
            all.insert(started, saved.to_owned());
        }
        for (paused, id) in [
            ("paused", started),
            ("recording_paused", reply["recording"].as_u64()),
        ] {
            if let Some(id) = id
                && item[paused] == true
            {
                self.streams.pause(id, true);
            }
        }
        let had_failed = let_go();
        self.back.runs.lock_ok().note(item.clone(), &reply);
        Ok((Some(reply), had_failed))
    }

    /// Says that `item` was started again, `reply` its start's answer: the stream, and each
    /// recording in its new file.
    fn tell_started(&self, item: &Value, reply: &Value) {
        let body = &item["body"];
        let stream = body["url"].as_str().filter(|u| !u.is_empty());
        let mut said: Vec<(&str, String, Value)> = Vec::new();
        if let (Some(url), Some(id)) = (stream, reply["id"].as_u64()) {
            let name = self.streams.name_of(id, url);
            let text = format!("{name}: the stream started again after a restart");
            let fields = json!({"destination": id, "name": name});
            said.push(("stream_started_again", text, fields));
        }
        // (A stream's recording as sent has an id of its own.)
        let id = match stream {
            Some(_) => &reply["recording"],
            None => &reply["id"],
        };
        if let (Some(id), Some(file)) = (id.as_u64(), reply["file"].as_str()) {
            let name = self.streams.name_of(id, file);
            let new = std::path::Path::new(file).file_name();
            let new = new.map_or(file.into(), |n| n.to_string_lossy());
            let text = format!("{name}: recording started again in a new file {new}");
            let mut fields = json!({"destination": id, "name": name, "file": file,
                "place": reply["place"]});
            if let Some(input) = item["input"].as_str().and_then(|u| self.sw.input_by_uid(u)) {
                fields["iso"] = json!(input);
                fields["input_label"] = json!(self.label_of(input));
            }
            said.push(("recording_started_again", text, fields));
        }
        for (event, text, mut fields) in said {
            if item["saved"].is_string() {
                fields["saved"] = item["saved"].clone();
            }
            idn_open_protocol::log::log(&format!("switcher: {text}"));
            self.events.emit(event, "warning", &text, fields);
        }
        self.show_changed();
    }

    /// Says that `item`, which waits as `id`, couldn't be started again, and why (`None`: it
    /// runs now); `gave_up`: it isn't tried any more.
    fn tell_failed(&self, id: u64, item: &Value, error: Option<&str>, gave_up: bool) {
        let (name, mut fields) = self.waiting_fields(id, item);
        let (level, text) = match error {
            None => {
                fields["over"] = json!(true);
                ("ok", format!("{name}: it runs again"))
            }
            Some(e) => {
                fields["error"] = json!(e);
                if gave_up {
                    fields["gave_up"] = json!(true);
                }
                (
                    if gave_up { "error" } else { "warning" },
                    not_started(&name, e, (!gave_up).then_some(id)),
                )
            }
        };
        self.say_waiting(level, &text, fields);
    }

    /// Says that `w` is no longer to be started again, by someone's doing: `why`.
    fn tell_let_go(&self, w: &Waiting, why: &str) {
        let (name, mut fields) = self.waiting_fields(w.id, &w.item);
        fields["over"] = json!(true);
        fields["let_go"] = json!(true);
        let text = format!("{name}: it isn't started again: {why}");
        self.say_waiting("ok", &text, fields);
    }

    fn say_waiting(&self, level: &str, text: &str, fields: Value) {
        idn_open_protocol::log::log(&format!("switcher: {text}"));
        self.events.emit("start_again_failed", level, text, fields);
        self.show_changed();
    }

    /// The name of `item`, which waits as `id`, and what its events and problem say of it.
    fn waiting_fields(&self, id: u64, item: &Value) -> (String, Value) {
        let name = self.item_name(item);
        let mut fields = json!({"name": name, "waiting": id});
        if item["saved"].is_string() {
            fields["saved"] = item["saved"].clone();
        }
        (name, fields)
    }

    /// The kept `item`'s name for people: no key in it.
    fn item_name(&self, item: &Value) -> String {
        let body = &item["body"];
        let given = |k: &str| body[k].as_str().map(str::trim).filter(|s| !s.is_empty());
        let target = given("url").or(given("file")).unwrap_or("");
        // (No stream has that id: its own name isn't looked for.)
        let own = given("name").map(str::to_owned);
        let name = own.unwrap_or_else(|| self.streams.name_of(u64::MAX, target));
        // (One given can quote the address.)
        hide_in_text(&name, item)
    }

    /// Those that couldn't be started again and are still tried, as problems (§S.37).
    pub(super) fn not_started_again(&self) -> Vec<Value> {
        let failed: Vec<(u64, Value, String)> = {
            let runs = self.back.runs.lock_ok();
            let all = runs.waiting.iter();
            all.filter_map(|w| Some((w.id, w.item.clone(), w.error.clone()?)))
                .collect()
        };
        let problem = |(id, item, error): (u64, Value, String)| {
            let (name, mut fields) = self.waiting_fields(id, &item);
            fields["error"] = json!(error);
            let text = not_started(&name, &error, Some(id));
            idn_web::problems::problem("start_again_failed", "warning", &text, fields)
        };
        failed.into_iter().map(problem).collect()
    }
}

/// `waits`: it is tried again, under this number.
fn not_started(name: &str, error: &str, waits: Option<u64>) -> String {
    let more = match waits {
        None => "it isn't tried any more".to_owned(),
        Some(id) => format!(
            "it is tried again (start_again_cancel with waiting {id} lets it go, and so does another started in its place)"
        ),
    };
    format!("{name}: it ran before the restart and couldn't be started again: {error}; {more}")
}

/// How well `started`, an item just started by hand, takes the place of `waiting`, one that
/// waits to be started again: the lower the better; `None`: it is another thing. A stream's is
/// one to the same address; a recording's, one of the same picture (the program, that mix,
/// that input), its file's name best the same. Two saved destinations are two things, whatever
/// they record.
fn takes_the_place(started: &Value, waiting: &Value) -> Option<u8> {
    let given = |i: &Value, k: &str| -> Option<String> {
        let v = i["body"][k].as_str().map(str::trim);
        v.filter(|s| !s.is_empty()).map(str::to_owned)
    };
    let url = |i: &Value| given(i, "url");
    if started["saved"].is_string() && waiting["saved"].is_string() {
        let same = started["saved"] == waiting["saved"];
        return (same || url(started).is_some() && url(started) == url(waiting)).then_some(0);
    }
    if url(started).is_some() || url(waiting).is_some() {
        return (url(started) == url(waiting)).then_some(0);
    }
    let same = |k: &str| started[k] == waiting[k];
    if !(same("cmd") && same("mix") && same("input")) {
        return None;
    }
    Some(match given(started, "file") == given(waiting, "file") {
        true => 1,
        false => 2,
    })
}

impl Runs {
    /// `item` runs, started with the answer `reply`.
    fn note(&mut self, mut item: Value, reply: &Value) {
        // (How it was as the last run ended: looked at anew.)
        if let Some(m) = item.as_object_mut() {
            for k in ["paused", "recording_paused", "ran_at"] {
                m.remove(k);
            }
        }
        if let Some(id) = reply["id"].as_u64() {
            let started = Started {
                item,
                recording: reply["recording"].as_u64(),
                backup: reply["backup"].as_u64(),
            };
            self.started.insert(id, started);
        }
    }

    /// `item` waits to be started again.
    fn wait(&mut self, item: Value) -> u64 {
        self.last_id += 1;
        self.waiting.push(Waiting {
            id: self.last_id,
            item,
            next: None,
            error: None,
            asked: None,
        });
        self.last_id
    }

    /// Neither one that waits nor one that is offered.
    fn none_left(&self) -> bool {
        self.waiting.is_empty() && self.offer.is_empty()
    }

    /// The one that waits as `id` no longer does.
    fn let_go(&mut self, id: u64) -> Option<Waiting> {
        let k = self.waiting.iter().position(|w| w.id == id)?;
        Some(self.waiting.remove(k))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::tests::small_service;
    use idn_common::testing::TempDir;
    use std::path::Path;

    pub(super) const LONG: Duration = Duration::from_secs(600);
    const SHORT: Duration = Duration::from_secs(60);

    /// The service ended as by a crash (its two files as they were), and the next one in
    /// its folder. A deliberate stop leaves neither.
    pub(super) fn crash(svc: Arc<Service>, dir: &Path) -> Arc<Service> {
        svc.save_on_air(&svc.sw.state_to_keep());
        svc.save_running();
        let left = [ON_AIR_FILE, RUNNING_FILE].map(|f| (dir.join(f), std::fs::read(dir.join(f))));
        stop(svc, dir);
        for (path, data) in left {
            if let Ok(data) = data {
                std::fs::write(path, data).unwrap();
            }
        }
        small_service(dir)
    }

    pub(super) fn stop(svc: Arc<Service>, dir: &Path) {
        assert!(svc.stop(Duration::from_secs(5)), "it ended");
        assert!(!dir.join(ON_AIR_FILE).exists() && !dir.join(RUNNING_FILE).exists());
    }

    pub(super) fn cmd(svc: &Service, name: &str, v: Value) -> Value {
        svc.command(name, &v)
            .unwrap_or_else(|e| panic!("{name}: {e}"))
    }

    pub(super) fn events(svc: &Service, name: &str) -> Vec<Value> {
        let all = svc.events.since_numbered(0).0.into_iter().map(|e| e.1);
        all.filter(|e| e["event"] == name).collect()
    }

    /// The labels on a program and a preview.
    pub(super) fn buses(svc: &Service, of: &Value) -> (String, String) {
        let label = |id: &Value| id.as_u64().map_or("".into(), |id| svc.label_of(id as u32));
        (label(&of["program"]), label(&of["preview"]))
    }

    pub(super) fn on(program: &str, preview: &str) -> (String, String) {
        (program.to_owned(), preview.to_owned())
    }

    /// The service ended with nobody asking for it, `change` made to what its `file` keeps,
    /// and the next one in its folder.
    pub(super) fn ended(
        svc: Arc<Service>,
        dir: &Path,
        file: &str,
        change: impl FnOnce(&mut Value),
    ) -> Arc<Service> {
        svc.save_on_air(&svc.sw.state_to_keep());
        svc.back.signalled(false);
        assert!(svc.stop(Duration::from_secs(5)), "it ended");
        changed(&dir.join(file), change);
        small_service(dir)
    }

    pub(super) fn changed(path: &Path, change: impl FnOnce(&mut Value)) {
        let mut kept: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        change(&mut kept);
        std::fs::write(path, kept.to_string()).unwrap();
    }

    /// The saved scenes without those named.
    fn without_scenes(labels: &'static [&'static str]) -> impl FnOnce(&mut Value) {
        move |kept| {
            let scenes = kept.as_array_mut().unwrap();
            let before = scenes.len();
            scenes.retain(|s| !labels.contains(&s["label"].as_str().unwrap()));
            assert_eq!(scenes.len() + labels.len(), before, "they were saved");
        }
    }

    /// The buses an event says are `missing`, the mixes' with their names.
    fn missing(event: &Value) -> Vec<String> {
        let all = event["missing"].as_array().unwrap().iter();
        let one = |m: &Value| {
            assert_eq!(m["error"], "its input isn't here any more", "{m}");
            let (bus, mix) = (m["bus"].as_str().unwrap(), m["mix"].as_str());
            mix.map_or(bus.to_owned(), |mix| format!("{mix} {bus}"))
        };
        all.map(one).collect()
    }

    /// Two scenes, A on program and B on preview, and a mix with B on program.
    pub(super) fn with_scenes(dir: &Path) -> Arc<Service> {
        let svc = small_service(dir);
        let scene =
            |l: &str| cmd(&svc, "add_input", json!({"scene": true, "label": l}))["id"].clone();
        let (a, b) = (scene("A"), scene("B"));
        cmd(&svc, "program", json!({ "id": a }));
        cmd(&svc, "preview", json!({ "id": b }));
        let mix = cmd(
            &svc,
            "add_mix",
            json!({"name": "Side", "format": "320x180"}),
        )["id"]
            .clone();
        cmd(&svc, "mix_program", json!({"mix": mix, "id": b}));
        cmd(&svc, "mix_preview", json!({"mix": mix, "id": a}));
        svc
    }

    /// What is on air is written as it changes, comes back after a crash, told by one event,
    /// and doesn't after a deliberate stop.
    #[test]
    fn what_was_on_air_comes_back_after_a_crash_only() {
        let dir = TempDir::new("switcher-crash-air");
        let svc = with_scenes(&dir);
        cmd(&svc, "ftb", json!({}));
        // (By its thread, no command of its own.)
        idn_common::testing::wait_for("what is on air, kept", Duration::from_secs(20), || {
            let kept: Option<Value> = std::fs::read(dir.join(ON_AIR_FILE))
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok());
            kept.is_some_and(|k| k["ftb"] == true && k["preview"].is_string())
        });
        let svc = crash(svc, &dir);
        let st = svc.state();
        assert_eq!(buses(&svc, &st), on("A", "B"));
        assert_eq!(buses(&svc, &st["mixes"][0]), on("B", "A"));
        assert_eq!(st["ftb"]["on"], true);
        let told = events(&svc, "back_on_air");
        assert_eq!(told.len(), 1, "{told:?}");
        assert_eq!(told[0]["label"], "A");
        stop(svc, &dir);
        let svc = small_service(&dir);
        assert_eq!(buses(&svc, &svc.state()), on("", ""));
        assert_eq!(svc.state()["ftb"]["on"], false);
        assert!(events(&svc, "back_on_air").is_empty());
        stop(svc, &dir);
    }

    /// The program's input is gone after a crash: one event says that the program is empty and
    /// why, none that it is back on air, though the preview and the mix are. With nothing left
    /// at all, one event too.
    #[test]
    fn a_program_whose_input_is_gone_is_said() {
        let dir = TempDir::new("switcher-crash-gone");
        let svc = ended(with_scenes(&dir), &dir, SCENES_FILE, without_scenes(&["A"]));
        let st = svc.state();
        assert_eq!(buses(&svc, &st), on("", "B"));
        assert!(events(&svc, "back_on_air").is_empty());
        let told = events(&svc, "not_back_on_air");
        assert_eq!(told.len(), 1, "{told:?}");
        assert_eq!(told[0]["level"], "error");
        assert_eq!(told[0]["error"], "its input isn't here any more");
        assert_eq!(missing(&told[0]), ["program", "Side preview"]);
        assert_eq!(
            (&told[0]["program"], &told[0]["preview"]),
            (&Value::Null, &st["preview"])
        );
        assert_eq!(told[0]["mixes"], json!([st["mixes"][0]["id"]]));
        let text = told[0]["text"].as_str().unwrap();
        assert!(text.starts_with("the program is empty"), "{text}");
        stop(svc, &dir);

        let dir = TempDir::new("switcher-crash-none");
        let gone = without_scenes(&["A", "B"]);
        let svc = ended(with_scenes(&dir), &dir, SCENES_FILE, gone);
        assert!(events(&svc, "back_on_air").is_empty());
        let told = events(&svc, "not_back_on_air");
        assert_eq!(told.len(), 1, "{told:?}");
        assert_eq!(
            missing(&told[0]),
            ["program", "preview", "Side program", "Side preview"]
        );
        stop(svc, &dir);
    }

    /// With the program back and another bus's input gone, the switcher is back on air, and
    /// the event names what isn't.
    #[test]
    fn back_on_air_names_what_is_not() {
        let dir = TempDir::new("switcher-crash-part");
        let gone = without_scenes(&["B"]);
        let svc = ended(with_scenes(&dir), &dir, SCENES_FILE, gone);
        assert_eq!(buses(&svc, &svc.state()), on("A", ""));
        assert!(events(&svc, "not_back_on_air").is_empty());
        let told = events(&svc, "back_on_air");
        assert_eq!(told.len(), 1, "{told:?}");
        assert_eq!(told[0]["label"], "A");
        assert_eq!(missing(&told[0]), ["preview", "Side program"]);
        stop(svc, &dir);
    }

    /// After a restart of the switcher's own nothing is said when all is back, and the same as
    /// after a crash when the program's input is gone.
    #[test]
    fn a_restart_of_its_own_says_what_is_gone_only() {
        let dir = TempDir::new("switcher-restart-gone");
        let restart = |svc: Arc<Service>| {
            let on_air = super::super::kept_program::on_air(&svc.sw.state_to_keep());
            let now = idn_common::epoch::secs();
            svc.back.air.hand_on(&svc.store, now, on_air);
            assert!(svc.stop(Duration::from_secs(5)), "it ended");
        };
        restart(with_scenes(&dir));
        let svc = small_service(&dir);
        assert_eq!(buses(&svc, &svc.state()), on("A", "B"));
        for event in ["back_on_air", "not_back_on_air", "was_running"] {
            assert!(events(&svc, event).is_empty(), "{event}");
        }
        restart(svc);
        changed(&dir.join(SCENES_FILE), without_scenes(&["A"]));
        let svc = small_service(&dir);
        assert!(events(&svc, "back_on_air").is_empty());
        let told = events(&svc, "not_back_on_air");
        assert_eq!(told.len(), 1, "{told:?}");
        assert_eq!(missing(&told[0]), ["program", "Side preview"]);
        stop(svc, &dir);
    }

    /// A transition half done, the program's and a mix's, comes back finished.
    #[test]
    fn a_half_done_transition_comes_back_finished() {
        let dir = TempDir::new("switcher-crash-half");
        let svc = with_scenes(&dir);
        cmd(&svc, "tbar", json!({"position": 0.3}));
        let mix = svc.state()["mixes"][0]["id"].clone();
        let slow = json!({"mix": mix, "kind": "mix", "duration": 10.0});
        cmd(&svc, "mix_transition", slow);
        cmd(&svc, "mix_auto", json!({ "mix": mix }));
        let svc = crash(svc, &dir);
        let st = svc.state();
        assert_eq!(buses(&svc, &st), on("B", "A"));
        assert_eq!(buses(&svc, &st["mixes"][0]), on("A", "B"));
        assert_eq!(st["transition"]["position"], 0.0);
        stop(svc, &dir);
    }

    /// Files that are damaged, or of a form this build doesn't know, stop no start and bring
    /// nothing back.
    #[test]
    fn a_file_that_makes_no_sense_is_passed_over() {
        let dir = TempDir::new("switcher-crash-bad");
        stop(with_scenes(&dir), &dir);
        let scenes: Value =
            serde_json::from_slice(&std::fs::read(dir.join(SCENES_FILE)).unwrap()).unwrap();
        let (now, uid) = (idn_common::epoch::secs(), &scenes[0]["uid"]);
        let stream = json!({"cmd": "stream_add", "body": {"url": "rtmp://127.0.0.1:9/a/k"}});
        for text in [
            "{\"program\": ".to_owned(),
            "[1, 2]".to_owned(),
            json!({"v": 2, "at": now, "program": uid, "items": [stream]}).to_string(),
            json!({"v": 1, "at": "now", "program": uid, "items": [stream]}).to_string(),
            json!({"v": 1, "at": now, "program": 7, "items": [{"cmd": "fly", "body": {}}, 3]})
                .to_string(),
        ] {
            for f in [ON_AIR_FILE, RUNNING_FILE] {
                std::fs::write(dir.join(f), &text).unwrap();
            }
            let svc = small_service(&dir);
            assert_eq!(buses(&svc, &svc.state()).0, "", "{text}");
            assert!(svc.back.runs.lock_ok().waiting.is_empty(), "{text}");
            assert!(events(&svc, "back_on_air").is_empty(), "{text}");
            stop(svc, &dir);
        }
    }

    /// On pretend time: a file is written when what it keeps changes and said again after a
    /// while; it counts for the limit since it was last said; it brings nothing back a
    /// fourth time in a row, but does after a run that lasted; and nothing is written after
    /// the end.
    #[test]
    fn a_file_tells_a_crash_from_a_stop() {
        let dir = TempDir::new("switcher-crash-file");
        let s = store::Store::new(dir.to_path_buf(), Arc::default());
        let run = || Kept::new(ON_AIR_FILE);
        let take = |k: &Kept, now: u64| k.take(&s, now, SHORT, LONG);
        let at = || s.value(ON_AIR_FILE).map(|v| v["at"].as_u64().unwrap());
        let what = json!({"program": "a"});
        let some = || Some(what.clone());

        let first = run();
        first.save(&s, 1000, Duration::ZERO, || None);
        assert_eq!(at(), None, "nothing to keep, no file");
        first.save(&s, 1000, Duration::ZERO, some);
        first.save(&s, 1010, Duration::ZERO, some);
        assert_eq!(at(), Some(1000));
        first.save(&s, 1030, Duration::ZERO, some);
        assert_eq!(at(), Some(1030), "said again");

        // Three starts that end at once, each after a crash; not a fourth.
        for _ in 0..MOST_RETURNS {
            assert_eq!(take(&run(), 1100), Last::Crash(what.clone()));
        }
        // That one's file stays as it was until the next save: a start that ends before it
        // loses nothing. With nothing left to keep, that save removes it.
        for _ in 0..2 {
            assert_eq!(take(&run(), 1100), Last::TooOften);
            assert_eq!(at(), Some(1030));
        }
        let next = run();
        assert_eq!(take(&next, 1100), Last::TooOften);
        next.save(&s, 1100, Duration::ZERO, || None);
        assert_eq!(at(), None);

        // A run that lasted begins the count again.
        first.save(&s, 2000, Duration::ZERO, some);
        for now in [2000, 2100, 2200, 2300, 2400] {
            let next = run();
            assert_eq!(take(&next, now), Last::Crash(what.clone()));
            next.save(&s, now + 100, SETTLED, some);
        }
        // Too long ago.
        for _ in 0..2 {
            let next = run();
            assert_eq!(take(&next, 2501 + LONG.as_secs()), Last::TooOld(601));
            assert_eq!(next.left(), Some((what.clone(), Some(2500))));
        }
        assert_eq!(at(), Some(2500));

        // Turned off.
        first.save(&s, 3000, Duration::ZERO, some);
        assert_eq!(run().take(&s, 3000, SHORT, Duration::ZERO), Last::Nothing);

        // From a time still to come (the clock isn't set): brought back, said, and from then
        // on by the clock as it is. A little ahead is a clock put right in passing.
        first.save(&s, 90_000, Duration::ZERO, some);
        let next = run();
        assert_eq!(take(&next, 3000), Last::Crash(what.clone()));
        assert!(next.clock_unset());
        next.save(&s, 3000, Duration::ZERO, some);
        assert_eq!(at(), Some(3000));
        let next = run();
        assert_eq!(take(&next, 2980), Last::Crash(what.clone()));
        assert!(!next.clock_unset());
        next.end(&s);

        // A restart of its own has its own limit; a stop leaves nothing, whatever comes after.
        run().hand_on(&s, 4000, some());
        assert_eq!(take(&run(), 4000), Last::Restart(what.clone()));
        run().hand_on(&s, 4000, some());
        assert_eq!(take(&run(), 4061), Last::TooOld(61));
        let last = run();
        last.save(&s, 5000, Duration::ZERO, some);
        last.end(&s);
        last.save(&s, 5100, Duration::ZERO, some);
        last.hand_on(&s, 5100, some());
        assert_eq!(at(), None);
    }

    /// A start's answer; `None` (counted as skipped) where this machine has no encoder.
    #[cfg(feature = "ffmpeg")]
    fn added(svc: &Service, v: &Value) -> Option<Value> {
        match svc.command("stream_add", v) {
            Err(e) if e.contains("encoder on this machine") => {
                idn_common::testing::skip("ffmpeg", e);
                None
            }
            r => Some(r.unwrap()),
        }
    }

    /// A recording and a stream that ran start again after a crash, the recording in a new
    /// file, each told by one event without its key; neither does after a deliberate stop,
    /// nor with the setting off, nor one that was removed.
    #[cfg(feature = "ffmpeg")]
    #[test]
    fn what_ran_starts_again_after_a_crash_only() {
        let dir = TempDir::new("switcher-crash-runs");
        let within = Duration::from_secs(30);
        let shown = |svc: &Service| svc.state()["streams"].as_array().unwrap().clone();
        let svc = small_service(&dir);
        let file = dir.join(FILES_DIR).join("take.mkv");
        let recording = json!({"file": file.to_string_lossy()});
        if added(&svc, &recording).is_none() {
            return;
        }
        // (Nobody answers at port 9.)
        let url = |k: &str| json!({"url": format!("rtmp://127.0.0.1:9/app/{k}"), "name": k});
        added(&svc, &url("Church")).unwrap();
        let gone = added(&svc, &url("Gone")).unwrap();
        cmd(&svc, "stream_remove", json!({"id": gone["id"]}));
        idn_common::testing::wait_for("the recording's pictures", within, || {
            let all = shown(&svc);
            let mut recordings = all.iter().filter(|s| s["kind"] == "recording");
            recordings.any(|s| s["bytes"].as_u64() > Some(1000))
        });

        let svc = crash(svc, &dir);
        idn_common::testing::wait_for("both started again", within, || {
            !events(&svc, "recording_started_again").is_empty()
                && !events(&svc, "stream_started_again").is_empty()
        });
        assert_eq!(shown(&svc).len(), 2);
        let (rec, stream) = (
            events(&svc, "recording_started_again"),
            events(&svc, "stream_started_again"),
        );
        assert_eq!((rec.len(), stream.len()), (1, 1));
        let new = Path::new(rec[0]["file"].as_str().unwrap());
        assert_eq!(new.file_name().unwrap(), "take (2).mkv");
        assert!(file.is_file() && new.is_file());
        assert_eq!(stream[0]["name"], "Church");
        assert!(!json!([rec, stream]).to_string().contains("rtmp://"));
        // Still kept as running, for the next crash.
        let kept = svc.running_to_keep().unwrap();
        assert_eq!(kept["items"].as_array().unwrap().len(), 2, "{kept}");

        stop(svc, &dir);
        let svc = small_service(&dir);
        assert!(svc.back.runs.lock_ok().waiting.is_empty() && shown(&svc).is_empty());

        added(&svc, &url("Church")).unwrap();
        cmd(&svc, "recordings", json!({"start_again": false}));
        let svc = crash(svc, &dir);
        assert!(svc.back.runs.lock_ok().waiting.is_empty() && shown(&svc).is_empty());
        let kept = svc.running_to_keep().unwrap();
        assert!(kept["items"].is_null(), "offered to the host only: {kept}");
        stop(svc, &dir);
    }

    /// One that can't be started again is a problem while it is tried, waits on in the file
    /// for the next crash, and is given up after a while.
    #[test]
    fn one_that_cannot_be_started_again_is_said() {
        let dir = TempDir::new("switcher-crash-not");
        let svc = small_service(&dir);
        let item = json!({"cmd": "stream_add", "mix": "Side",
            "body": {"url": "rtmp://127.0.0.1:9/app/hush", "name": "Church"}});
        let id = svc.back.runs.lock_ok().wait(item.clone());
        let now = Instant::now();
        assert!(svc.start_again(now, LONG));
        assert!(svc.start_again(now + TRY_AGAIN, LONG));
        let told = events(&svc, "start_again_failed");
        assert_eq!(told.len(), 1, "once for one reason: {told:?}");
        assert_eq!(told[0]["error"], "the mix Side isn't here");
        assert!(!told[0].to_string().contains("hush"));
        let problems = svc.state()["problems"].clone();
        let mut problems = problems.as_array().unwrap().iter();
        let problem = problems.find(|p| p["problem"] == "start_again_failed");
        let problem = problem.expect("its problem");
        assert_eq!(
            (&problem["name"], &problem["waiting"]),
            (&json!("Church"), &json!(id))
        );
        let how = format!("start_again_cancel with waiting {id} ");
        assert!(problem.to_string().contains(&how), "{problem}");
        assert_eq!(svc.running_to_keep(), Some(json!({ "items": [item] })));
        assert!(!svc.start_again(now + LONG, LONG));
        assert_eq!(events(&svc, "start_again_failed")[1]["gave_up"], true);
        assert!(svc.not_started_again().is_empty() && svc.running_to_keep().is_none());
        stop(svc, &dir);
    }

    /// Told to end by a signal that nobody asked for (whoever ran it ended), what was on air
    /// comes back at the next start, whatever is closed after it; by one that was asked for,
    /// it doesn't.
    #[test]
    fn only_a_stop_that_was_asked_for_leaves_nothing() {
        let dir = TempDir::new("switcher-crash-signal");
        let svc = with_scenes(&dir);
        svc.save_on_air(&svc.sw.state_to_keep());
        svc.back.signalled(false);
        assert!(svc.stop(Duration::from_secs(5)), "it ended");
        assert!(dir.join(ON_AIR_FILE).exists());
        let svc = small_service(&dir);
        assert_eq!(buses(&svc, &svc.state()), on("A", "B"));
        assert_eq!(events(&svc, "back_on_air").len(), 1);
        svc.back.signalled(true);
        assert!(!dir.join(ON_AIR_FILE).exists());
        stop(svc, &dir);
    }

    /// What is from a time still to come is brought back and the clock said; what ended too
    /// long ago isn't, and that is said, for what was on air and for what ran.
    #[test]
    fn a_clock_not_set_and_a_crash_too_long_ago_are_said() {
        let dir = TempDir::new("switcher-crash-clock");
        let left = |svc: Arc<Service>, at: u64| {
            svc.save_on_air(&svc.sw.state_to_keep());
            svc.back.signalled(false);
            assert!(svc.stop(Duration::from_secs(5)), "it ended");
            let path = dir.join(ON_AIR_FILE);
            let mut kept: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            kept["at"] = json!(at);
            std::fs::write(&path, kept.to_string()).unwrap();
        };
        let now = idn_common::epoch::secs();
        left(with_scenes(&dir), now + 86_400);
        let svc = small_service(&dir);
        assert_eq!(buses(&svc, &svc.state()), on("A", "B"));
        assert_eq!(events(&svc, "clock_not_set").len(), 1);

        left(svc, now - 7200);
        let ran = json!({"v": FORM, "at": now - 7200, "returns": 0,
            "items": [{"cmd": "stream_add", "body": {"url": "rtmp://127.0.0.1:9/app/old"}}]});
        std::fs::write(dir.join(RUNNING_FILE), ran.to_string()).unwrap();
        let svc = small_service(&dir);
        assert_eq!(buses(&svc, &svc.state()), on("", ""));
        assert!(events(&svc, "clock_not_set").is_empty());
        for event in ["not_back_on_air", "start_again_failed"] {
            let told = events(&svc, event);
            assert_eq!(told.len(), 1, "{event}: {told:?}");
            let why = told[0]["error"].as_str().unwrap();
            assert!(why.contains("ended 2 h ago"), "{event}: {why}");
        }
        assert!(svc.back.runs.lock_ok().waiting.is_empty());
        stop(svc, &dir);
    }

    /// One of two that wait is let go by the command, by the number its problem has: it is
    /// neither tried nor kept any more, the other is. A number nothing waits under is refused.
    #[test]
    fn one_that_waits_is_let_go_alone() {
        let dir = TempDir::new("switcher-crash-cancel");
        let svc = small_service(&dir);
        let item = |k: &str| {
            json!({"cmd": "stream_add", "mix": "Side",
                "body": {"url": format!("rtmp://127.0.0.1:9/app/{k}"), "name": k}})
        };
        for k in ["Stays", "Goes"] {
            svc.back.runs.lock_ok().wait(item(k));
        }
        let now = Instant::now();
        assert!(svc.start_again(now, LONG));
        let failed = events(&svc, "start_again_failed");
        let goes = failed.iter().find(|e| e["name"] == "Goes").unwrap();
        let cancel = json!({"waiting": goes["waiting"]});
        cmd(&svc, "start_again_cancel", cancel.clone());
        let again = svc.command("start_again_cancel", &cancel);
        assert!(again.is_err(), "{again:?}");
        let told = events(&svc, "start_again_failed");
        let last = told.last().unwrap();
        assert_eq!(
            (&last["name"], &last["let_go"]),
            (&json!("Goes"), &json!(true))
        );
        assert!(svc.start_again(now + TRY_AGAIN, LONG));
        assert_eq!(events(&svc, "start_again_failed").len(), 3);
        assert_eq!(svc.not_started_again().len(), 1);
        assert_eq!(
            svc.running_to_keep(),
            Some(json!({ "items": [item("Stays")] }))
        );
        stop(svc, &dir);
    }

    /// One started by hand ends the one that waits for the same thing, and only that one.
    #[test]
    fn one_started_by_hand_takes_the_place_of_the_one_that_waits() {
        let dir = TempDir::new("switcher-crash-place");
        let svc = small_service(&dir);
        let recording = |f: &str| json!({"cmd": "stream_add", "body": {"file": f}});
        let iso = |uid: &str| json!({"cmd": "iso_add", "input": uid, "body": {"file": "i.mkv"}});
        let url = "rtmp://127.0.0.1:9/app/k";
        let ids: Vec<u64> = {
            let mut runs = svc.back.runs.lock_ok();
            let all = [
                recording("a.mkv"),
                recording("b.mkv"),
                iso("one"),
                json!({"cmd": "stream_add", "body": {"url": url}}),
                json!({"cmd": "stream_add", "saved": "d1", "body": {"file": "s.mkv"}}),
            ];
            all.into_iter().map(|i| runs.wait(i)).collect()
        };
        let place = |started: Value| {
            let gone = svc.back.runs.lock_ok().replaced_by(&started).0;
            gone.map(|w| w.id)
        };
        assert_eq!(place(iso("two")), None, "another input");
        let other = json!({"cmd": "stream_add", "body": {"url": "rtmp://127.0.0.1:9/app/other"}});
        assert_eq!(place(other), None, "another address");
        let saved = json!({"cmd": "stream_add", "saved": "d2", "body": {"file": "b.mkv"}});
        assert_eq!(place(saved), Some(ids[1]), "the same file's name");
        assert_eq!(place(recording("new.mkv")), Some(ids[0]), "the program's");
        assert_eq!(place(iso("one")), Some(ids[2]));

        let body = json!({"url": url, "name": "By hand"});
        svc.note_started("stream_add", &body, &json!({"id": 9}), None);
        let told = events(&svc, "start_again_failed");
        assert_eq!(told.len(), 1, "{told:?}");
        assert_eq!(
            (&told[0]["waiting"], &told[0]["over"]),
            (&json!(ids[3]), &json!(true))
        );
        let left: Vec<u64> = {
            let runs = svc.back.runs.lock_ok();
            runs.waiting.iter().map(|w| w.id).collect()
        };
        assert_eq!(left, [ids[4]]);
        stop(svc, &dir);
    }

    /// One let go while its disk is looked at isn't started, and its file goes again. The
    /// disk is looked at with nothing held: here the lock for starting is.
    #[cfg(feature = "ffmpeg")]
    #[test]
    fn one_let_go_while_its_disk_is_looked_at_is_not_started() {
        let dir = TempDir::new("switcher-crash-late");
        let svc = small_service(&dir);
        let file = dir.join(FILES_DIR).join("late.mkv");
        let item = json!({"cmd": "stream_add", "body": {"file": file.to_string_lossy()}});
        let id = svc.back.runs.lock_ok().wait(item);
        std::thread::scope(|s| {
            let held = svc.starting.lock_ok();
            let tries = s.spawn(|| svc.start_again(Instant::now(), LONG));
            let within = Duration::from_secs(20);
            idn_common::testing::wait_for("its file", within, || file.exists());
            assert!(svc.back.runs.lock_ok().let_go(id).is_some());
            drop(held);
            assert!(!tries.join().unwrap(), "none waits");
        });
        assert!(!file.exists() && svc.streams.running().is_empty());
        stop(svc, &dir);
    }

    /// An address that begins to run while another start to it looks at its disk isn't
    /// started twice, whether that other is one after a crash or one by hand.
    #[cfg(feature = "ffmpeg")]
    #[test]
    fn an_address_is_not_started_twice() {
        let dir = TempDir::new("switcher-crash-twice");
        let svc = small_service(&dir);
        let within = Duration::from_secs(20);
        let body = |k: &str| {
            let file = dir.join(FILES_DIR).join(format!("{k}.mkv"));
            let url = format!("rtmp://127.0.0.1:9/app/{k}");
            (json!({"url": url, "record": file.to_string_lossy()}), file)
        };
        let (again, by_hand) = (body("again"), body("hand"));
        if added(&svc, &json!({"url": "rtmp://127.0.0.1:9/app/first"})).is_none() {
            return;
        }
        // (As a start that has the lock does it.)
        let start = |v: &Value| {
            let v = json!({"url": v["url"]});
            svc.streams.add(&svc.sw, &v, None).unwrap();
        };
        let item = json!({"cmd": "stream_add", "body": again.0});
        svc.back.runs.lock_ok().wait(item);
        std::thread::scope(|s| {
            let held = svc.starting.lock_ok();
            let tries = s.spawn(|| svc.start_again(Instant::now(), LONG));
            idn_common::testing::wait_for("its file", within, || again.1.exists());
            start(&again.0);
            drop(held);
            assert!(!tries.join().unwrap(), "it waits no more");
        });
        assert_eq!(svc.streams.running().len(), 2);
        std::thread::scope(|s| {
            let held = svc.starting.lock_ok();
            let asked = s.spawn(|| svc.command("stream_add", &by_hand.0));
            idn_common::testing::wait_for("its file", within, || by_hand.1.exists());
            start(&by_hand.0);
            drop(held);
            let answer = asked.join().unwrap();
            assert!(answer.is_err_and(|e| e.contains("already running")));
        });
        assert_eq!(svc.streams.running().len(), 3);
        assert!(!again.1.exists() && !by_hand.1.exists());
        stop(svc, &dir);
    }

    /// What runs is looked at again and again while streams are started: none just started is
    /// taken for one that ended.
    #[cfg(feature = "ffmpeg")]
    #[test]
    fn one_just_started_is_kept_as_running() {
        let dir = TempDir::new("switcher-crash-look");
        let svc = small_service(&dir);
        let done = AtomicBool::new(false);
        let started = std::thread::scope(|s| {
            s.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    svc.save_running();
                    std::thread::yield_now();
                }
            });
            let url = |n: usize| json!({"url": format!("rtmp://127.0.0.1:9/app/{n}")});
            let started = (0..4).filter(|n| added(&svc, &url(*n)).is_some()).count();
            done.store(true, Ordering::Relaxed);
            started
        });
        let kept = svc.running_to_keep();
        let items = kept.as_ref().and_then(|k| k["items"].as_array());
        assert_eq!(items.map_or(0, Vec::len), started);
        stop(svc, &dir);
    }
}
