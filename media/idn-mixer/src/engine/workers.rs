//! The console's background work: switchers and their outputs watched, routes and
//! feeds sent, plugins watched and synced, state saved, the engine's run loop.

use super::*;

mod clock;
mod routing;
mod switchers;
pub(super) use clock::{Behind, Held, HeldAt, SlowBlocks, SlowCounts, WorstLate, run};
use routing::*;
pub(super) use routing::{
    ToldLate, feed_outputs, outputs_late_ms, say_late, send_feeds, send_routes, update_routed,
};
use switchers::*;
pub(super) use switchers::{watch_switcher, watch_switcher_outputs};

/// Talkers not said again for this long are forgotten (§M.28.3): a transmitter repeats
/// them every 2 s (voice-out), so a program that ended without its last `<idn_talkers/>`
/// (killed, crashed) leaves no names behind for longer than this.
pub(super) const TALKERS_FORGET: Duration = Duration::from_secs(5);

/// Names in one `<idn_talkers>` element at most, and characters in one name: what an
/// input's name can show.
const MAX_TALKERS: usize = 32;
const MAX_TALKER_NAME: usize = 64;
/// The longest talker id kept, in characters: a longer one is taken as none (an id cut
/// short would be another's).
const MAX_TALKER_ID: usize = 256;

/// Who is talking, from a transmitter's metadata: each talker in its `<idn_talkers>`
/// element (`<idn_talkers><talker name="Alice" id="alice"/>…</idn_talkers>`; empty:
/// nobody), in order, as (name, lasting id): blank names left out, `id` optional (an
/// older sender gives none; blank or too long: none). `None`: the metadata says nothing
/// about talkers.
pub(super) fn talkers_of(xml: &str) -> Option<Vec<(String, Option<String>)>> {
    if !xml.contains("idn_talkers") {
        return None;
    }
    let all = idn_open_protocol::xml::parse_fragment(xml)?;
    let e = all.iter().find_map(|e| {
        if e.name == "idn_talkers" {
            Some(e)
        } else {
            e.child("idn_talkers")
        }
    })?;
    Some(
        e.children_named("talker")
            .filter_map(|t| {
                let name = t.attr("name")?.trim();
                let id = t
                    .attr("id")
                    .map(str::trim)
                    .filter(|i| !i.is_empty() && i.chars().count() <= MAX_TALKER_ID);
                (!name.is_empty()).then_some((name, id))
            })
            .take(MAX_TALKERS)
            .map(|(n, id)| {
                (
                    n.chars().take(MAX_TALKER_NAME).collect(),
                    id.map(str::to_owned),
                )
            })
            .collect(),
    )
}

/// A transmitter's metadata: its talkers, when it names them, kept (and kept from being
/// forgotten: each element counts, changed or not).
pub(super) fn note_talkers(talkers: &Mutex<super::Talkers>, tx: &str, xml: &str) {
    if let Some(who) = talkers_of(xml) {
        talkers
            .lock_ok()
            .insert(tx.to_owned(), (who, Instant::now()));
    }
}

/// What the desk's saving and watching thread remembers from one round to the next, kept
/// over a restart of its loop ([`watch_plugins`]).
pub(super) struct Watched {
    tick: u64,
    last_restart: Option<Instant>,
    /// The wait before the next start of the plugin host, growing while it keeps stopping
    /// (a plugin that crashes as it loads); back to the first once it runs for a minute.
    restarts: idn_common::backoff::Backoff,
    restart_wait: Duration,
    /// A rate to run at already said in the log (run by hand: said once).
    rate_said: u32,
    /// How late the outputs were last said to be, and when.
    late_said: Option<(Instant, ToldLate)>,
    /// The files not read at the start, tried again.
    unread: late_settings::Tries,
    saved: SavedDesk,
}

impl Watched {
    pub(super) fn new(sh: &Shared) -> Watched {
        Watched {
            tick: 0,
            last_restart: None,
            restarts: idn_common::backoff::Backoff::new(
                Duration::from_secs(5),
                Duration::from_secs(60),
            ),
            restart_wait: Duration::ZERO,
            rate_said: 0,
            late_said: None,
            unread: late_settings::Tries::new(&sh.cfg),
            saved: SavedDesk {
                bytes: sh
                    .cfg
                    .state_dir
                    .as_ref()
                    .and_then(|d| std::fs::read(d.join(DESK_FILE)).ok())
                    .unwrap_or_default(),
                from: None,
            },
        }
    }
}

/// Watches the plugin host: started again when it stops (the strips pass on dry
/// meanwhile, and their plugins come back with their last state); plugins that couldn't be
/// loaded tried again now and then; plugins' states read about once a second while they
/// change.
pub(super) fn watch_plugins(sh: &Arc<Shared>, st: &mut Watched) {
    let Watched {
        tick,
        last_restart,
        restarts,
        restart_wait,
        rate_said,
        late_said,
        unread,
        saved,
    } = st;
    while !sh.stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(250));
        *tick += 1;
        // (First: a plugin loading below may take its time.)
        say_late(sh, late_said);
        // A chain stuck for 10 s: set aside, the host started again without it. (Not while
        // an export runs: it waits longer for its plugins, and says so itself.)
        if !sh.render.running()
            && let Some(chain) = sh.plugins.stuck_too_long()
        {
            // (The host let go of with the desk let go: its last drop stops its process.)
            no_plugins(sh);
            idn_open_protocol::log::log(&format!(
                "mixer: {} stopped answering for 10 s: set aside, the plugin host started again",
                crate::plugins::strip_name(chain)
            ));
            sh.plugins.set_aside(chain);
            sync_plugins(sh, false);
            continue;
        }
        // (A host that couldn't be started is tried again as one that stopped: an untouched
        // desk stayed without its plugins.)
        if sh.plugins.stopped() || sh.plugins.host_missing() {
            no_plugins(sh);
            let wanted = crate::plugins::any_wanted(&sh.said.settings());
            // Not more than once in 5 s, then 10, 20 … up to a minute (a plugin that
            // crashes as it loads). The rest of the round runs meanwhile: routing, saving,
            // the failure watch (all waited out the wait).
            if !wanted {
                // (With no plugin in use nothing is started, and the next plugin waits for
                // nothing: the look at the settings lets the host go and says it, once.)
                sync_plugins(sh, false);
            } else if !last_restart.is_some_and(|t| t.elapsed() < *restart_wait) {
                idn_open_protocol::log::log(
                    "mixer: the plugin host doesn't run; starting it again",
                );
                *last_restart = Some(Instant::now());
                *restart_wait = restarts.next();
                sync_plugins(sh, false);
            }
        } else if restarts.current().is_some()
            && last_restart.is_some_and(|t| t.elapsed() >= Duration::from_secs(60))
        {
            restarts.reset();
        }
        // A plugin that couldn't be loaded, tried again in its turn (its strip plays on
        // without its plugins until it loads). Not while an export runs: its sound would
        // change in the middle.
        if !sh.plugins.stopped() && !sh.render.running() && sh.plugins.retry_due() {
            sync_plugins(sh, false);
        }
        if tick.is_multiple_of(4) {
            super::problems::tell_outputs(sh);
            store_states(sh, false, None);
            late_settings::look(sh, unread);
            save_desk(sh, saved);
            save_again(sh);
            kept_delays::keep(sh, false);
            // (Every 5 s: what couldn't be read of the lists taken up once it can be.)
            if tick.is_multiple_of(20) {
                for file in [SNAPSHOTS_FILE, SNAPSHOT_ORDER_FILE, PRESETS_FILE] {
                    let _ = file_known(sh, file);
                }
            }
            rate_moved(sh, saved, rate_said);
            // (A lost output card is opened again in place, as the input is: card.rs.)
            // `restart` (§M.28): saved, then started again at once by the supervisor (a
            // recording started since: once it ends).
            if sh.restart_wanted.load(Ordering::SeqCst) {
                let _no_start = sh.starting.lock_ok();
                if sh.recorder.lock_ok().is_none() && sh.recording_busy.load(Ordering::SeqCst) == 0
                {
                    idn_open_protocol::log::log("mixer: restart asked for: starting again");
                    store_states(sh, true, None);
                    save_desk(sh, saved);
                    kept_delays::keep(sh, true);
                    idn_common::log::exit(idn_common::supervisor::AGAIN_NOW);
                }
            }
        }
        // Plugins whose latency became known (or changed) once running: the strips line
        // up again. (Asked less often while nothing about the plugins changes.)
        if sh.plugins.latency_due(Instant::now()) && sh.plugins.poll_latency() {
            let chains = sh.plugins.chains();
            idn_open_protocol::log::log(&format!("mixer: plugin latency now {chains:?}"));
            set_chains(sh, chains);
        }
        tell_sleepers(sh);
        update_routed(sh);
    }
    // Stopping: the last changes kept.
    store_states(sh, true, None);
    save_desk(sh, saved);
}

/// The rate the desk is to run at now (§N.40): asked for at its start, else its own,
/// else the machine's (from its start's command, else as the Node says now).
fn rate_wanted(sh: &Shared) -> u32 {
    let valid = |r: &u32| idn_open_protocol::node::rate::valid(*r);
    sh.cfg
        .rate
        .filter(valid)
        .or(sh.said.settings().rate.filter(valid))
        .or(sh.cfg.machine_rate.filter(valid))
        .unwrap_or_else(idn_open_protocol::node::rate::machine)
}

/// A rate other than the one it runs at: under the Node's supervisor (`IDN_SUPERVISED`)
/// the desk is saved and the program ends with `AGAIN_NOW`, which the supervisor starts
/// again at once (a second of silence); run by hand, it says so once. Not while it records
/// (the recording's last two seconds were cut): it waits.
fn rate_moved(sh: &Shared, saved: &mut SavedDesk, said: &mut u32) {
    let want = rate_wanted(sh);
    if want == sh.rate || *said == want {
        return;
    }
    // Not while it records: it starts again once the recording ends. No recording starts
    // from the check to the exit.
    let _no_start = sh.starting.lock_ok();
    if sh.recorder.lock_ok().is_some()
        || sh.recording_busy.load(std::sync::atomic::Ordering::SeqCst) > 0
    {
        return;
    }
    if idn_common::switches::on("IDN_SUPERVISED") {
        idn_open_protocol::log::log(&format!(
            "mixer: the desk's rate is now {}: starting again",
            idn_open_protocol::node::rate::label(want)
        ));
        store_states(sh, true, None);
        save_desk(sh, saved);
        kept_delays::keep(sh, true);
        idn_common::log::exit(idn_common::supervisor::AGAIN_NOW);
    }
    *said = want;
    idn_open_protocol::log::log(&format!(
        "mixer: the desk's rate is set to {}: start the desk again to use it",
        idn_open_protocol::node::rate::label(want)
    ));
}

/// The desk's settings as last written: their bytes, and the settings they were made
/// from (settings are only ever swapped whole, never changed in place, so the same `Arc`
/// means the same settings).
#[derive(Default)]
pub(super) struct SavedDesk {
    pub(super) bytes: Vec<u8>,
    pub(super) from: Option<Arc<Settings>>,
}

/// Before a change of what `file` holds: the file read again if it couldn't be, and taken up;
/// refused with why while it can't be, or while it is one [`late_settings`] takes.
pub(super) fn file_known(sh: &Shared, file: &'static str) -> Result<(), String> {
    state_files::look(sh, file);
    // (Held until it is taken up: a change meanwhile would be lost.)
    let mut unread = sh.unread.lock_ok();
    let Some(why) = unread.get(file).cloned() else {
        return Ok(());
    };
    let dir = sh.cfg.state_dir.as_deref();
    sh.files.note(dir, file);
    let read = match file {
        SNAPSHOTS_FILE => {
            let (n, outputs) = sh.said.shape();
            load_snapshots(dir, n, outputs).map(|v| *sh.snapshots.lock_ok() = v)
        }
        SNAPSHOT_ORDER_FILE => load_state(dir, file, |b| serde_json::from_slice(b).ok())
            .map(|v| *sh.snapshot_order.lock_ok() = v),
        PRESETS_FILE => load_presets(dir).map(|v| *sh.presets.lock_ok() = v),
        DELAYS_FILE => {
            kept_delays::load(dir).map(|v| sh.kept_delays.take_in(v, &sh.said.settings()))
        }
        _ => return Err(why),
    };
    match read {
        Ok(()) => {
            unread.remove(file);
            sh.version.bump();
            Ok(())
        }
        Err(why) => {
            unread.insert(file, why.clone());
            Err(why)
        }
    }
}

/// Whether `file`, held in memory since the start, couldn't be read then: not saved over,
/// and a problem.
pub(super) fn not_to_save(sh: &Shared, file: &'static str) -> bool {
    let Err(why) = file_known(sh, file) else {
        return false;
    };
    note_saved(sh, file, Err(io::Error::other(why)));
    true
}

/// Writes the desk's settings (with the plugins' states) if they changed since `last`.
pub(super) fn save_desk(sh: &Shared, last: &mut SavedDesk) {
    let Some(dir) = &sh.cfg.state_dir else {
        return;
    };
    if not_to_save(sh, DESK_FILE) {
        return;
    }
    // Whole or not at all, one writer at a time (the watcher and the stop hook), the
    // settings read inside it: read before, an older one could be written last (wide
    // run 2026-12-03).
    let _one = sh.saving.desk.lock_ok();
    // (The desk's own: never those an export plays its moves with.)
    let s = super::moves::own_settings(sh);
    // The same settings as last written: nothing to serialise (this runs each second).
    if last.from.as_ref().is_some_and(|f| Arc::ptr_eq(f, &s)) {
        return;
    }
    // Serialised with the desk let go (it took the clock's lock with it).
    let Ok(b) = serde_json::to_vec(&*s) else {
        return;
    };
    if b == last.bytes {
        // (Changed back to what the file holds since a save that failed.)
        note_saved(sh, DESK_FILE, Ok(()));
        last.from = Some(s);
        return;
    }
    let done = state_files::write(sh, dir, DESK_FILE, &b);
    if done.is_ok() {
        last.bytes = b;
        last.from = Some(s);
    }
    note_saved(sh, DESK_FILE, done);
}

/// Keeps what saving `file` came to: one that couldn't be saved is a problem
/// (`state_not_saved`) until it is, said in the log once and once more when it is saved.
pub(super) fn note_saved(sh: &Shared, file: &'static str, done: io::Result<()>) {
    let mut unsaved = sh.unsaved.lock_ok();
    let line = match done {
        Ok(()) => {
            if unsaved.remove(file).is_none() {
                return;
            }
            Some(format!("mixer: {file} is saved again"))
        }
        Err(e) => {
            let e = e.to_string();
            let was = unsaved.insert(file, e.clone());
            if was.as_ref() == Some(&e) {
                return;
            }
            was.is_none().then(|| {
                format!("mixer: {file} couldn't be saved: {e} (what is kept there is out of date)")
            })
        }
    };
    // (Said with the list let go: the log may be on that disk too, and the watch reads it.)
    drop(unsaved);
    if let Some(line) = line {
        idn_open_protocol::log::log(&line);
    }
    sh.version.bump();
}

/// The small files that couldn't be saved, tried again (the desk's settings are by
/// [`save_desk`], each second).
fn save_again(sh: &Shared) {
    let unsaved: Vec<&str> = sh.unsaved.lock_ok().keys().copied().collect();
    if unsaved.contains(&SWITCHERS_FILE) {
        save_switchers(sh);
    }
    if unsaved.contains(&SNAPSHOT_FILE) {
        save_snapshot_name(sh);
    }
}

/// Writes the name of the snapshot last saved or recalled.
pub(super) fn save_snapshot_name(sh: &Shared) {
    let Some(dir) = &sh.cfg.state_dir else {
        return;
    };
    // One writer at a time, the name read inside it, as `save_desk`.
    let _one = sh.saving.name.lock_ok();
    let Some(name) = sh.snapshot.lock_ok().clone() else {
        return;
    };
    let done = std::fs::create_dir_all(dir)
        .and_then(|()| idn_common::fsutil::write_atomic(&dir.join(SNAPSHOT_FILE), name.as_bytes()));
    note_saved(sh, SNAPSHOT_FILE, done);
}

pub(super) fn save_switchers(sh: &Shared) {
    let Some(dir) = &sh.cfg.state_dir else {
        return;
    };
    if not_to_save(sh, SWITCHERS_FILE) {
        return;
    }
    // One writer at a time, the list read inside it, as `save_desk` (a
    // list read before another's save could be written after it).
    let _one = sh.saving.switchers.lock_ok();
    let body = serde_json::to_vec_pretty(&*sh.switchers.lock_ok()).unwrap_or_default();
    // (Whole or not at all: a cut-off file lost every switcher.)
    let done = state_files::write(sh, dir, SWITCHERS_FILE, &body);
    note_saved(sh, SWITCHERS_FILE, done);
}

/// Plugins' states read into the settings (those changed, or all), without a new version
/// (nothing the panel shows changed). `within`: [`Plugins::refresh`]'s. The plugins whose
/// state couldn't be read or stored: the settings have the one from before.
pub(super) fn store_states(
    sh: &Shared,
    all: bool,
    within: Option<Duration>,
) -> Vec<plugins::StateOld> {
    // (Read once the export running is done: the settings aren't changed meanwhile.)
    if sh.render.running() {
        return sh.plugins.changed_since(super::render::BUSY);
    }
    let plugins::Refreshed {
        new: states,
        mut old,
    } = sh.plugins.refresh(all, within);
    if !states.is_empty() {
        let mut stored = Vec::new();
        let done = change_settings(sh, false, |s| {
            stored = plugins::store_states(s, &states);
            Ok(())
        });
        match done {
            Ok(()) => sh.plugins.committed(&stored),
            Err(e) => old.extend(sh.plugins.not_stored(&states, &e)),
        }
    }
    old
}

/// Brings the plugin host's chains in line with the settings, and tells the desk.
/// `recall`: after a whole-desk load (its plugin states loaded over ones just read).
pub(super) fn sync_plugins(sh: &Shared, recall: bool) {
    let _turn = sh.syncing.lock_ok();
    let s = sh.said.settings();
    // (Nothing of the plugins changed, as with nearly every change of the desk: the
    // host and the desk have what they need.)
    if !recall && sh.plugins.as_applied(&s) {
        return;
    }
    let (io, chains) = sh.plugins.apply(&s, recall);
    // (What comes back is freed here, the host it had among it: its last drop stops its
    // process.)
    // (Made again, with its rings, if the clock's thread ended with it in hand: nothing else
    // would tell the desk of these plugins before the next change. The same host replaces
    // itself.)
    asks::put(sh, || {
        let (chains, rings) = rings_for(sh, chains.clone());
        Ask::Plugins {
            plugins: io.clone(),
            chains,
            rings,
            old: None,
        }
    });
    tell_sleepers(sh);
}

/// The desk without its plugins: the host it had let go here, not by the clock's thread
/// (a host's last drop stops its process).
fn no_plugins(sh: &Shared) {
    drop(asks::tell(
        sh,
        Ask::Plugins {
            plugins: None,
            chains: BTreeMap::new(),
            rings: crate::desk::Rings::default(),
            old: None,
        },
    ));
}

/// Which chains may sleep now, told to the desk; those whose plugins changed run again.
pub(super) fn tell_sleepers(sh: &Shared) {
    let (tails, changed) = sh.plugins.sleepers();
    let tails = crate::desk::Sleepers::new(&tails);
    drop(asks::tell(sh, Ask::Sleepers { tails, changed }));
}

/// The rings the desk's delay lines need for `chains`, made here: the desk only says
/// which. (`chains` goes there and back.)
fn rings_for(sh: &Shared, chains: BTreeMap<u32, u32>) -> (BTreeMap<u32, u32>, crate::desk::Rings) {
    loop {
        let wanted = Ask::RingsWanted {
            chains: chains.clone(),
            rings: crate::desk::Rings::new(sh.said.shape().0),
        };
        // (Lost with a clock's thread that ended: only looked at, so asked again.)
        if let Ok(Ask::RingsWanted { chains, mut rings }) = asks::ask(sh, wanted) {
            rings.make();
            return (chains, rings);
        }
    }
}

/// The chains' latencies as they are now, told to the desk: the strips line up again. What
/// that takes is made, and what it replaces freed, with the desk let go.
pub(super) fn set_chains(sh: &Shared, chains: BTreeMap<u32, u32>) {
    // (Made again, with its rings, if the clock's thread ended with it in hand.)
    asks::put(sh, || {
        let (chains, rings) = rings_for(sh, chains.clone());
        Ask::Chains { chains, rings }
    });
}

/// Changes the desk's settings: `f` on a copy, normalised, then swapped in by the clock's
/// thread between two blocks ([`put_in_force`]); the clone, the change, the
/// normalising and freeing the old settings are done with the desk let go. (The plugins' saved
/// states, hundreds of kB, are shared between the copies, not copied.)
/// None is lost to another made at the same time: those that wait go together ([`Changes`]).
/// It is in force when this returns; within commands run together ([`Console::together`]),
/// when those are.
/// Refused while an export runs ([`super::render::BUSY`]), but for the export's own moves.
/// `f` is called once more where another change it was made on couldn't be put in force: what
/// it leaves outside the settings is then the last call's.
pub(super) fn change_settings(
    sh: &Shared,
    slow: bool,
    f: impl FnMut(&mut Settings) -> Result<(), String>,
) -> Result<(), String> {
    change_settings_at(sh, None, slow, f)
}

/// [`change_settings`] that begins at sample `at` of the desk's timeline (`None`: the next
/// block's first; see [`crate::desk::Seen::next_sample`]). What is said of the settings has
/// it when this returns, also while it waits for its sample; a change made meanwhile that
/// begins sooner leaves it to its own.
pub(super) fn change_settings_at(
    sh: &Shared,
    at: Option<i64>,
    slow: bool,
    mut f: impl FnMut(&mut Settings) -> Result<(), String>,
) -> Result<(), String> {
    let (n, outputs) = sh.said.shape();
    let change = |now: &Arc<Settings>| -> Result<Arc<Settings>, String> {
        let mut s = (**now).clone();
        f(&mut s)?;
        Ok(Arc::new(s.normalised(n, outputs)))
    };
    if at.is_some() || slow || super::moves::replaying() {
        sh.editing.change_alone(sh, at, slow, change)
    } else if together::stepping(sh) {
        together::add(sh, change)
    } else {
        sh.editing.join(sh, change)
    }
}

#[cfg(test)]
mod late_tests {
    use super::WorstLate;

    /// The worst late start over the 10 s running and the 10 s before; the one before
    /// that forgotten.
    #[test]
    fn the_worst_late_start_over_two_windows() {
        let w = WorstLate::default();
        assert_eq!(w.worst(), 0);
        w.note(300, false);
        w.note(100, false);
        assert_eq!(w.worst(), 300);
        // A new 10 s: the 300 still counts, as the window just ended.
        w.note(50, true);
        assert_eq!(w.worst(), 300);
        w.note(80, false);
        // Another: the 300 is gone, the 80 is the ended window's.
        w.note(10, true);
        assert_eq!(w.worst(), 80);
        w.note(900, false);
        assert_eq!(w.worst(), 900);
    }

    /// Falling behind: blocks past the threshold one after another are one time, a block
    /// on time ends it; the worst of all and of the newest time, the time behind in
    /// frames; the frames run counted apart.
    #[test]
    fn blocks_behind_one_after_another_count_once() {
        use super::Behind;
        let b = Behind::new(5.0);
        let mut run = false;
        // At the threshold: not behind.
        assert!(!b.note(5_000, 128, &mut run));
        assert!(b.note(9_000, 128, &mut run));
        assert!(b.note(12_000, 128, &mut run));
        assert!(b.note(6_000, 128, &mut run));
        b.ran(4 * 128);
        let s = b.state(48_000);
        assert_eq!(
            (s.count, s.worst_ms, s.last_ms, s.threshold_ms),
            (1, 12.0, 12.0, 5.0)
        );
        assert!(s.now);
        assert_eq!(b.take_round_worst_ms(), 12.0);
        assert_eq!(b.take_round_worst_ms(), 0.0);
        assert_eq!(b.take_round_fell(), (3, 12.0), "the latest alone");
        assert_eq!(b.take_round_fell(), (0, 0.0), "taken once");
        // Going on: only what it grows by.
        assert!(b.note(11_000, 128, &mut run));
        assert_eq!(b.take_round_fell(), (1, 0.0));
        assert!(b.note(12_500, 128, &mut run));
        assert_eq!(b.take_round_fell(), (1, 0.5));
        assert!((s.total_ms - 3.0 * 128.0 * 1000.0 / 48_000.0).abs() < 1e-9);
        assert_eq!(b.samples_run(), 512);
        // On time, then behind again (skipped blocks, 60 ms late): a second time, its
        // own latest.
        assert!(!b.note(100, 128, &mut run));
        assert!(!b.state(48_000).now);
        assert!(b.note(60_000, 10 * 128, &mut run));
        let s = b.state(48_000);
        assert_eq!((s.count, s.worst_ms, s.last_ms), (2, 60.0, 60.0));
        assert_eq!(b.take_round_fell(), (1, 60.0), "skipped together: one");
        assert!(!b.note(0, 128, &mut run));
        assert!(b.note(7_000, 128, &mut run));
        let s = b.state(48_000);
        assert_eq!((s.count, s.worst_ms, s.last_ms), (3, 60.0, 7.0));
        // The threshold raised: what was behind is on time now.
        b.set_threshold_ms(10.0);
        assert!(!b.note(7_000, 128, &mut run));
        assert_eq!(b.state(48_000).threshold_ms, 10.0);
        // Skipped blocks don't count as run.
        assert_eq!(b.samples_run(), 512);
    }

    /// A long stretch of late blocks is as far behind as its latest block, not as all of
    /// them together; two apart are added up.
    #[test]
    fn a_long_stretch_behind_is_as_late_as_its_latest_block() {
        use super::Behind;
        let b = Behind::new(5.0);
        let mut run = false;
        for _ in 0..1000 {
            assert!(b.note(10_000, 128, &mut run));
        }
        assert_eq!(b.take_round_fell(), (1000, 10.0));
        for late in [0, 8_000, 0, 6_000] {
            b.note(late, 128, &mut run);
        }
        assert_eq!(b.take_round_fell(), (2, 14.0));
    }
}

#[cfg(test)]
mod held_tests {
    use super::{Held, HeldAt};
    use std::time::Duration;

    /// A wake later than a block is counted with its CPU, the latest kept with its own; one
    /// within a block, or within a millisecond of a shorter block, isn't.
    #[test]
    fn a_late_wake_is_counted_with_its_cpu() {
        let h = Held::default();
        let ms = Duration::from_millis;
        h.woke(ms(2), ms(2), || panic!("on time: no CPU asked for"));
        h.woke(ms(1), Duration::from_micros(333), || Some(9));
        assert_eq!(h.state(), Default::default());
        assert_eq!(h.take_round_worst(), HeldAt::default());
        h.woke(ms(7), ms(2), || Some(0));
        h.woke(ms(3), ms(2), || None);
        let s = h.state();
        assert_eq!((s.count, s.worst_ms, s.worst_cpu), (2, 7.0, Some(0)));
        assert_eq!((s.last_ms, s.last_cpu), (3.0, None));
        let latest = HeldAt {
            ms: 7.0,
            cpu: Some(0),
        };
        assert_eq!(h.take_round_worst(), latest);
        assert_eq!(h.take_round_worst(), HeldAt::default(), "taken once");
        assert_eq!(h.state().count, 2);
    }

    /// The desk's wait for a block, on pretend time: a thread run 3 ms after the time it
    /// waited for is counted with 3 ms; one run on time, or late without having waited, isn't.
    #[test]
    fn a_wait_that_ends_late_is_counted() {
        use idn_audio::timed_desk::{DeskCards, Moment};
        let h = Held::default();
        let mut desk = DeskCards::new(48_000, 64, 0).desk_side();
        let at = |mono: i64| Moment {
            mono,
            now: mono.into(),
            clock: idn_sound::time::Clock::Site(7),
        };
        let mut now = 1_000_000_000;
        for (k, held_ns) in [(0, 0), (1, 0), (2, 3_000_000), (3, 0), (4, 0), (5, 0)] {
            let timed = desk.look(k, at(now)).or_else(|to_go| {
                now += to_go.as_nanos() as i64 + held_ns;
                desk.look(k, at(now))
            });
            let period = Duration::from_micros(1_333);
            h.woke(timed.expect("a block").woken_late, period, || Some(1));
        }
        let s = h.state();
        assert_eq!((s.count, s.last_ms, s.last_cpu), (1, 3.0, Some(1)));
    }
}

#[cfg(test)]
mod parking_tests {
    use super::to_place;

    /// Parked until first routed (or added by hand); a route taken away
    /// never parks it again; the user's own parking stays.
    #[test]
    fn placed_the_first_time_routed_and_never_parked_by_routing() {
        // A fresh desk, nothing routed: nothing placed (all wait, parked).
        assert_eq!(to_place(false, &[None, None], &[false, false]), None);
        // Channel 2 routed: it goes on.
        assert_eq!(
            to_place(false, &[None, None], &[false, true]),
            Some(vec![false, true])
        );
        // Its route gone again: nothing to do (it stays on: shown is set).
        assert_eq!(to_place(false, &[None, Some(true)], &[false, false]), None);
        // Parked by the user, then routed: stays parked.
        assert_eq!(
            to_place(false, &[Some(false), Some(true)], &[true, true]),
            None
        );
        // Automatic parking: routing decides every time; nothing placed.
        assert_eq!(to_place(true, &[None, None], &[true, true]), None);
    }

    /// A switcher's output brought in by itself goes on no channel (§M.17; it went on two, to main): the channels on its two inputs that are not
    /// yet placed are parked; one on the desk already, or parked by the user, is left.
    #[test]
    fn channels_on_a_switchers_inputs_are_parked() {
        use super::to_park;
        // Eight channels on their own inputs, none placed: inputs 7–8 (from 0: 6, 7).
        let fresh = vec![(None, 0, None); 8];
        assert_eq!(to_park(&fresh, [6, 7]), [6, 7]);
        // Channel 1 patched to input 8, channel 2's backup on input 7; channel 8 on the
        // desk already; channel 7 patched away to input 3.
        let mut some = fresh.clone();
        some[0].0 = Some(8);
        some[1].1 = 7;
        some[7].2 = Some(true);
        some[6].0 = Some(3);
        assert_eq!(to_park(&some, [6, 7]), [0, 1]);
        // No input (0): none.
        assert_eq!(to_park(&[(Some(0), 0, None)], [0, 1]), Vec::<usize>::new());
    }
}

#[cfg(test)]
mod source_tests;
