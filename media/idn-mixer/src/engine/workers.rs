//! The console's background work: switchers and their outputs watched, routes and
//! feeds sent, plugins watched and synced, state saved, the engine's run loop.

use super::*;

mod clock;
mod routing;
mod switchers;
pub(super) use clock::{Behind, Held, HeldAt, WorstLate, run};
use routing::*;
pub(super) use routing::{
    feed_outputs, outputs_late_ms, say_late, send_feeds, send_routes, update_routed,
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
    late_said: Option<(Instant, Vec<f64>)>,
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
            let old = sh.desk.lock_ok().set_plugins(None, BTreeMap::new());
            drop(old);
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
            let old = sh.desk.lock_ok().set_plugins(None, BTreeMap::new());
            drop(old);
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
            // The failure watch (§M.27), each second.
            super::problems::watch(sh);
            store_states(sh, false, None);
            late_settings::look(sh, unread);
            save_desk(sh, saved);
            save_again(sh);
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
                    std::process::exit(idn_common::supervisor::AGAIN_NOW);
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
        std::process::exit(idn_common::supervisor::AGAIN_NOW);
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
fn not_to_save(sh: &Shared, file: &'static str) -> bool {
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
fn note_saved(sh: &Shared, file: &'static str, done: io::Result<()>) {
    let mut unsaved = sh.unsaved.lock_ok();
    match done {
        Ok(()) => {
            if unsaved.remove(file).is_none() {
                return;
            }
            idn_open_protocol::log::log(&format!("mixer: {file} is saved again"));
        }
        Err(e) => {
            let e = e.to_string();
            let was = unsaved.insert(file, e.clone());
            if was.as_ref() == Some(&e) {
                return;
            }
            if was.is_none() {
                idn_open_protocol::log::log(&format!(
                    "mixer: {file} couldn't be saved: {e} (what is kept there is out of date)"
                ));
            }
        }
    }
    drop(unsaved);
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
    // (The host before dropped with the desk let go: its last drop stops its process.)
    let mut rings = rings_for(sh, &chains);
    let old = sh.desk.lock_ok().set_plugins_in(io, chains, &mut rings);
    drop((old, rings));
    tell_sleepers(sh);
}

/// Which chains may sleep now, told to the desk; those whose plugins changed run again.
pub(super) fn tell_sleepers(sh: &Shared) {
    let (tails, changed) = sh.plugins.sleepers();
    sh.desk.lock_ok().set_sleepers(&tails, &changed);
}

/// The rings the desk's delay lines need for `chains`, made with the desk let go.
fn rings_for(sh: &Shared, chains: &BTreeMap<u32, u32>) -> crate::desk::Rings {
    let mut rings = crate::desk::Rings::new();
    sh.desk.lock_ok().rings_wanted(chains, &mut rings);
    rings.make();
    rings
}

/// The chains' latencies as they are now, told to the desk: the strips line up again. What
/// that takes is made, and what it replaces freed, with the desk let go.
pub(super) fn set_chains(sh: &Shared, chains: BTreeMap<u32, u32>) {
    let mut rings = rings_for(sh, &chains);
    sh.desk.lock_ok().set_chains_in(chains, &mut rings);
    drop(rings);
}

/// Changes the desk's settings: `f` on a copy, normalised, then swapped in. Only the swap
/// holds the desk, which the clock thread takes every block; the clone, the change, the
/// normalising and freeing the old settings are done with it let go. (The plugins' saved
/// states, hundreds of kB, are shared between the copies, not copied.)
/// Changes take turns on `editing`, so none is lost to another made at the same time.
/// Refused while an export runs ([`super::render::BUSY`]), but for the export's own moves.
pub(super) fn change_settings(
    sh: &Shared,
    slow: bool,
    f: impl FnOnce(&mut Settings) -> Result<(), String>,
) -> Result<(), String> {
    let _turn = sh.editing.lock_ok();
    if sh.render.running() && !super::moves::replaying() {
        return Err(super::render::BUSY.into());
    }
    let (now, (n, outputs)) = (sh.said.settings(), sh.said.shape());
    let mut s = (*now).clone();
    f(&mut s)?;
    let s = s.normalised(n, outputs);
    let (iem_meter_hz, behind_ms) = (s.iem_meter_hz, s.behind_ms);
    // The suppressors it turns on made first, the desk let go; the effect units of
    // a new kind, the output patch and the IEM lanes too. What they replace is
    // freed below, the desk let go.
    let (nr, fx) = {
        let d = sh.desk.lock_ok();
        (d.denoisers_needed(&s), d.fx_needed(&s))
    };
    let made = crate::desk::Prepared::make(&s, outputs, sh.rate, nr, fx);
    let old = sh.desk.lock_ok().set_normalised_with(s, slow, made);
    // To the mix moves' writer while it records (§M.35).
    super::moves::changed(sh, &now);
    // Mirrored in this edit's turn: two edits racing can't leave it the older one's.
    sh.iem_meter_hz.store(iem_meter_hz, Ordering::Relaxed);
    sh.behind.set_threshold_ms(behind_ms);
    drop(old);
    drop(now);
    Ok(())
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
        assert!((s.total_ms - 3.0 * 128.0 * 1000.0 / 48_000.0).abs() < 1e-9);
        assert_eq!(b.samples_run(), 512);
        // On time, then behind again (skipped blocks, 60 ms late): a second time, its
        // own latest.
        assert!(!b.note(100, 128, &mut run));
        assert!(!b.state(48_000).now);
        assert!(b.note(60_000, 10 * 128, &mut run));
        let s = b.state(48_000);
        assert_eq!((s.count, s.worst_ms, s.last_ms), (2, 60.0, 60.0));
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
}

#[cfg(test)]
mod held_tests {
    use super::{Held, HeldAt};
    use std::time::{Duration, Instant};

    /// A wake later than a block is counted with its CPU, the latest kept with its own; one
    /// within a block, or within a millisecond of a shorter block, isn't.
    #[test]
    fn a_late_wake_is_counted_with_its_cpu() {
        let h = Held::default();
        let t = Instant::now();
        let ms = Duration::from_millis;
        h.woke(t, t + ms(2), ms(2), || panic!("on time: no CPU asked for"));
        h.woke(t, t + ms(1), Duration::from_micros(333), || Some(9));
        assert_eq!(h.state(), Default::default());
        assert_eq!(h.take_round_worst(), HeldAt::default());
        h.woke(t, t + ms(7), ms(2), || Some(0));
        h.woke(t, t + ms(3), ms(2), || None);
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
