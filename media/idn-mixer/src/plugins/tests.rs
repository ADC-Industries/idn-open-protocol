use super::*;
use std::path::PathBuf;

/// A stuck mark goes with its chain: once the chain isn't wanted, it no longer counts
/// toward setting it aside (and ending the host).
#[test]
fn a_removed_chains_stuck_mark_goes() {
    let p = Plugins::new(idn_plugin_host::host_program_at(PathBuf::from(
        "/nonexistent/idn-plugin-host",
    )));
    p.stuck_since.lock_ok().insert(
        1,
        std::time::Instant::now() - std::time::Duration::from_secs(20),
    );
    assert_eq!(p.stuck_too_long(), Some(1));
    let _ = p.apply(&Settings::new(2), false);
    assert_eq!(p.stuck_too_long(), None);
    assert!(p.errors().is_empty());
}

/// The chains' latency is asked for each round while the plugins settle after a change and
/// while a window is open, and once a second after that.
#[test]
fn latency_is_asked_for_less_often_once_settled() {
    let p = Plugins::new(idn_plugin_host::host_program_at(PathBuf::from(
        "/nonexistent/idn-plugin-host",
    )));
    let start = Instant::now();
    assert!(p.latency_due(start), "just made");
    // Settled, and asked at `at`: due again a second later, not at the rounds between.
    let at = start + LATENCY_SETTLES + Duration::from_secs(5);
    *p.latency_asked.lock_ok() = at;
    for ms in [250, 500, 750] {
        assert!(!p.latency_due(at + Duration::from_millis(ms)), "{ms} ms");
    }
    assert!(p.latency_due(at + LATENCY_EVERY));
    // A plugin's window open: each round.
    p.windows.lock_ok().insert((1, 0));
    assert!(p.latency_due(at + Duration::from_millis(250)));
    p.heard()
        .event(&json!({"event": "editor_closed", "chain": 1, "index": 0}));
    assert!(!p.latency_due(at + Duration::from_millis(250)));
    // A parameter moved in a plugin's own window: each round again for a while.
    *p.moved.lock_ok() = start;
    p.heard()
        .event(&json!({"event": "param", "chain": 1, "index": 0, "param": 3, "value": 0.5}));
    let now = Instant::now();
    *p.latency_asked.lock_ok() = now;
    assert!(p.latency_due(now + Duration::from_millis(250)));
    // Asking counts as asked, with nothing built too.
    assert!(!p.poll_latency());
    assert!(*p.latency_asked.lock_ok() >= now);
}

fn insert(key: &str, state: &str, bypass: bool) -> Insert {
    Insert {
        key: key.into(),
        name: key.into(),
        bypass,
        state: state.into(),
    }
}

fn chain(inserts: Vec<Insert>) -> Built {
    Built {
        channels: 2,
        inserts,
        latency: 0,
        fresh: BTreeSet::new(),
    }
}

/// The panel's calls don't wait for an apply under way (it holds its turn,
/// not `built`, while the host loads a plugin).
#[test]
fn the_panel_does_not_wait_for_an_apply() {
    let p = Arc::new(Plugins::new(idn_plugin_host::host_program_at(
        PathBuf::from("/nonexistent/idn-plugin-host"),
    )));
    p.built
        .lock_ok()
        .insert(1, chain(vec![insert("clap:/a#x", "s0", false)]));
    // An apply under way, as far as the others can tell.
    let turn = p.applying.lock_ok();
    let (tx, rx) = std::sync::mpsc::channel();
    let q = p.clone();
    std::thread::spawn(move || {
        let r = (q.check(1, 0), q.check(1, 1).is_err(), q.chains());
        let _ = tx.send(r);
    });
    let (ok, past_end, chains) = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the panel waited for the apply");
    drop(turn);
    assert_eq!(ok, Ok(()));
    assert!(past_end);
    assert_eq!(chains, BTreeMap::from([(1, 0)]));
}

/// A state read from a plugin while an apply talked to the host is kept, with its
/// mark; the apply's other changes (bypass, latency) go in.
#[test]
fn a_state_read_meanwhile_is_not_lost() {
    let before = chain(vec![
        insert("clap:/a#x", "s0", false),
        insert("clap:/b#y", "t0", false),
    ]);
    let mut next = before.clone();
    next.inserts[0].bypass = true;
    next.inserts[1].state = "t1".into();
    // Meanwhile: plugin 0's knob turned and read.
    let mut live = before.clone();
    live.inserts[0].state = "s9".into();
    live.fresh.insert(0);
    merge_in_place(&mut live, &before, &next, 2, Some(64));
    assert_eq!(live.inserts[0].state, "s9");
    assert!(live.inserts[0].bypass);
    assert!(live.fresh.contains(&0));
    assert_eq!(live.inserts[1].state, "t1");
    assert_eq!(live.latency, 64);
}

/// A mark the apply took off goes; one taken off meanwhile isn't put back; plugins the
/// apply didn't get to (an error) stay as they are.
#[test]
fn marks_and_unfinished_plugins_merge_as_they_should() {
    let mut before = chain(vec![
        insert("clap:/a#x", "s0", false),
        insert("clap:/b#y", "t0", false),
        insert("clap:/c#z", "u0", false),
    ]);
    before.fresh.extend([0, 1]);
    let mut next = before.clone();
    next.fresh.remove(&0);
    next.inserts[2].bypass = true;
    let mut live = before.clone();
    live.fresh.remove(&1);
    live.latency = 12;
    merge_in_place(&mut live, &before, &next, 2, None);
    assert!(live.fresh.is_empty());
    assert!(!live.inserts[2].bypass);
    assert_eq!(live.latency, 12);
}

/// Setting a chain aside drops everything built and moves the epoch, so an apply
/// under way doesn't write back what it built in the old host.
#[test]
fn setting_aside_drops_all_and_moves_the_epoch() {
    let p = Plugins::new(idn_plugin_host::host_program_at(PathBuf::from(
        "/nonexistent/idn-plugin-host",
    )));
    p.built
        .lock_ok()
        .insert(3, chain(vec![insert("clap:/a#x", "s0", false)]));
    let epoch = p.epoch.load(Ordering::SeqCst);
    p.set_aside(3);
    assert_ne!(p.epoch.load(Ordering::SeqCst), epoch);
    assert!(p.chains().is_empty());
    assert!(p.failed.lock_ok().has(3));
}

/// A plugin's state is saved as the plain string it was, and a copy of the
/// settings shares the text instead of copying it.
#[test]
fn plugin_states_save_as_before_and_copies_share_them() {
    let i = insert("clap:/a#x", "c3RhdGU=", true);
    let text = serde_json::to_string(&i).unwrap();
    assert_eq!(
        text,
        r#"{"key":"clap:/a#x","name":"clap:/a#x","bypass":true,"state":"c3RhdGU="}"#
    );
    let back: Insert = serde_json::from_str(&text).unwrap();
    assert_eq!(back, i);
    let none: Insert = serde_json::from_str(r#"{"key":"k"}"#).unwrap();
    assert!(none.state.is_empty());
    assert_eq!(format!("{:?}", i.state), format!("{:?}", "c3RhdGU="));
    let copy = i.clone();
    assert!(
        std::ptr::eq(copy.state.as_str(), i.state.as_str()),
        "a copy shares the text"
    );
}

/// A thread's sound in plugin `plugin` of chain `chain`.
fn audio(chain: u32, plugin: usize) -> Running {
    Running {
        chain,
        plugin: Some(plugin),
        main: false,
    }
}

/// Chains as built.
fn built_with(chains: &[(u32, Vec<Insert>)]) -> BTreeMap<u32, Built> {
    chains
        .iter()
        .map(|(id, ins)| (*id, chain(ins.clone())))
        .collect()
}

/// The chains wanted, as built.
fn want_of(built: &BTreeMap<u32, Built>) -> BTreeMap<u32, (u16, Vec<Insert>)> {
    built
        .iter()
        .map(|(&id, b)| (id, (b.channels, b.inserts.clone())))
        .collect()
}

/// A crash while one plugin processed sound sets that plugin aside
/// (bypassed), not its chain's others nor other chains.
#[test]
fn a_crash_while_one_plugin_processed_sets_only_that_one_aside() {
    let built = built_with(&[
        (
            3,
            vec![
                insert("clap:/eq#e", "", false),
                insert("clap:/rev#r", "", false),
            ],
        ),
        (5, vec![insert("clap:/comp#c", "", false)]),
    ]);
    let mut blame = Blame::default();
    let now = std::time::Instant::now();
    let (chain, b) = blame
        .crashed(&[audio(3, 1)], &built, now, CRASH_WINDOW)
        .expect("blamed");
    assert_eq!((chain, b.key.as_str(), b.nth), (3, "clap:/rev#r", 0));
    let mut want = want_of(&built);
    let notes = blame.apply_to(&mut want);
    assert!(want[&3].1[1].bypass, "the one that crashed: bypassed");
    assert!(
        !want[&3].1[0].bypass && !want[&5].1[0].bypass,
        "the others run"
    );
    assert_eq!(notes.len(), 1);
    let note = &notes[&(3, 1)];
    assert!(note.why.contains("clap:/rev#r"), "{notes:?}");
    assert_eq!(note.place.as_ref().map(|p| p.index), Some(1));
}

/// A crash that can't be tied to one plugin's sound blames none (it counts toward
/// giving up, as before).
#[test]
fn a_crash_not_tied_to_one_plugin_blames_none() {
    let built = built_with(&[
        (3, vec![insert("clap:/a#x", "", false)]),
        (5, vec![insert("clap:/b#y", "", false)]),
    ]);
    let mut blame = Blame::default();
    let now = std::time::Instant::now();
    let w = CRASH_WINDOW;
    // Nothing noted (no shared memory, or between blocks).
    assert_eq!(blame.crashed(&[], &built, now, w), None);
    // A plugin's window, loading or saving: the chain's main thread.
    let main = Running {
        chain: 3,
        plugin: Some(0),
        main: true,
    };
    assert_eq!(blame.crashed(&[main], &built, now, w), None);
    // One chain's sound and another's window at once.
    assert_eq!(blame.crashed(&[audio(5, 0), main], &built, now, w), None);
    // A chain's processors being replaced (no one plugin), or a chain not built.
    let swap = Running {
        chain: 3,
        plugin: None,
        main: false,
    };
    assert_eq!(blame.crashed(&[swap], &built, now, w), None);
    assert_eq!(blame.crashed(&[audio(9, 0)], &built, now, w), None);
    assert!(blame.blamed.is_empty());
}

/// Several plugins processing at once: not told apart by one crash; the one that was
/// processing at the crash before too (within the window) is blamed.
#[test]
fn several_processing_at_once_blame_the_one_in_both_crashes() {
    let built = built_with(&[
        (1, vec![insert("clap:/a#x", "", false)]),
        (2, vec![insert("clap:/b#y", "", false)]),
        (3, vec![insert("clap:/c#z", "", false)]),
    ]);
    let w = CRASH_WINDOW;
    let t0 = std::time::Instant::now();
    let mut blame = Blame::default();
    assert_eq!(
        blame.crashed(&[audio(1, 0), audio(2, 0)], &built, t0, w),
        None
    );
    let later = t0 + Duration::from_secs(5);
    let (chain, b) = blame
        .crashed(&[audio(2, 0), audio(3, 0)], &built, later, w)
        .expect("the one in both");
    assert_eq!((chain, b.key.as_str()), (2, "clap:/b#y"));
    // Suspects older than the window don't count.
    let mut blame = Blame::default();
    assert_eq!(
        blame.crashed(&[audio(1, 0), audio(2, 0)], &built, t0, w),
        None
    );
    let too_late = t0 + w + Duration::from_secs(1);
    assert_eq!(
        blame.crashed(&[audio(2, 0), audio(3, 0)], &built, too_late, w),
        None
    );
}

/// A blamed plugin stays set aside while others are added around it; bypassing it
/// (and back) or removing it lets it go.
#[test]
fn a_blame_lasts_until_the_plugin_is_removed_or_bypassed_and_back() {
    let built = built_with(&[(
        3,
        vec![
            insert("clap:/a#x", "", false),
            insert("clap:/b#y", "", false),
        ],
    )]);
    let now = std::time::Instant::now();
    let mut blame = Blame::default();
    blame
        .crashed(&[audio(3, 1)], &built, now, CRASH_WINDOW)
        .expect("blamed");
    // Another plugin added before it: still the one set aside.
    let mut want = want_of(&built);
    want.get_mut(&3)
        .unwrap()
        .1
        .insert(0, insert("clap:/n#w", "", false));
    let notes = blame.apply_to(&mut want);
    assert!(want[&3].1[2].bypass);
    assert!(!want[&3].1[0].bypass && !want[&3].1[1].bypass);
    assert!(notes.contains_key(&(3, 2)), "its place now");
    // Bypassed by the strip itself: let go of; turned on again, it runs.
    let mut want = want_of(&built);
    want.get_mut(&3).unwrap().1[1].bypass = true;
    assert!(blame.apply_to(&mut want).is_empty());
    let mut want = want_of(&built);
    assert!(blame.apply_to(&mut want).is_empty());
    assert!(!want[&3].1[1].bypass);
    // Removed: let go of.
    blame
        .crashed(&[audio(3, 1)], &built, now, CRASH_WINDOW)
        .expect("blamed again");
    let mut want = want_of(&built);
    want.get_mut(&3).unwrap().1.remove(1);
    assert!(blame.apply_to(&mut want).is_empty());
    assert!(blame.blamed.is_empty());
}

/// A chain dropped takes its windows with it: a plugin's window toggled after isn't
/// taken for open (the toggle closed a window that wasn't there).
#[test]
fn a_dropped_chains_windows_are_forgotten() {
    let p = Plugins::new(idn_plugin_host::host_program_at(PathBuf::from(
        "/nonexistent/idn-plugin-host",
    )));
    p.built
        .lock_ok()
        .insert(3, chain(vec![insert("clap:/a#x", "s0", false)]));
    p.windows.lock_ok().insert((3, 1));
    assert!(p.editor_open(3, 1));
    let _ = p.apply(&Settings::new(2), false);
    assert!(!p.editor_open(3, 1));
}

/// A plugin set aside shows with the strip's errors, but isn't a failure to load: a
/// plugin added to that strip isn't taken out for it.
#[test]
fn a_set_aside_plugin_shows_with_the_errors_but_does_not_refuse_new_ones() {
    let p = Plugins::new(idn_plugin_host::host_program_at(PathBuf::from(
        "/nonexistent/idn-plugin-host",
    )));
    p.notes
        .lock_ok()
        .insert((3, 0), "clap:/b#y crashed the plugin host".into());
    p.errors
        .lock_ok()
        .insert(5, "clap:/c#z: not a plugin".into());
    let all = p.errors();
    assert_eq!(all.len(), 2);
    assert!(
        all.iter().any(|e| e["strip"] == strip_name(3)
            && e["error"].as_str().unwrap_or("").contains("crashed"))
    );
    let load = p.load_errors();
    assert_eq!(load.len(), 1);
    assert_eq!(load[0]["strip"], strip_name(5));
}

/// A plugin that couldn't be started again shows with its strip's errors until it can, and
/// neither counts as a chain that stopped answering (the host was let go of ten seconds
/// on) nor refuses a plugin added; it goes with its chain.
#[test]
fn a_plugin_that_cant_start_again_is_said_and_its_chain_goes_on() {
    let p = Plugins::new(idn_plugin_host::host_program_at(PathBuf::from(
        "/nonexistent/idn-plugin-host",
    )));
    let heard = p.heard();
    let failed = |index: usize| {
        heard.event(
            &json!({"event": "plugin_failed", "chain": 3, "index": index,
            "error": format!("P{index} couldn't be started again")}),
        );
    };
    failed(0);
    failed(1);
    assert!(p.stuck_since.lock_ok().is_empty());
    assert!(p.load_errors().is_empty());
    let all = p.errors();
    // Each by its place.
    assert_eq!(all.len(), 2);
    for (i, e) in all.iter().enumerate() {
        assert_eq!(e["strip"], strip_name(3));
        assert_eq!(e["index"], i);
        assert_eq!(e["error"], format!("P{i} couldn't be started again"));
    }
    // One started again since: the other's stays, also when the strip answers again.
    heard.event(&json!({"event": "plugin_running", "chain": 3, "index": 0}));
    heard.event(&json!({"event": "running", "chain": 3}));
    assert_eq!(p.errors()[0]["error"], "P1 couldn't be started again");
    let two = vec![
        insert("clap:/a#x", "s0", false),
        insert("clap:/b#y", "s0", false),
    ];
    p.built.lock_ok().insert(3, chain(two));
    let e = p.errors().remove(0);
    assert_eq!((&e["index"], &e["key"]), (&json!(1), &json!("clap:/b#y")));
    let _ = p.apply(&Settings::new(2), false);
    assert!(p.errors().is_empty());
    // A chain whose sound ended is stuck.
    heard.event(&json!({"event": "failed", "chain": 3, "error": "ended"}));
    assert!(p.stuck_since.lock_ok().contains_key(&3));
    assert_eq!(p.errors()[0]["error"], "ended");
}

/// A chain that failed before stays said so when the host can't be started (it was told as
/// over), and one whose plugin's file isn't there isn't tried again meanwhile.
#[test]
fn a_failed_chain_stays_failed_while_the_host_is_down() {
    let p = Plugins::new(idn_plugin_host::host_program_at(PathBuf::from(
        "/nonexistent/idn-plugin-host",
    )))
    .with_retry(Duration::ZERO, Duration::ZERO);
    let mut s = Settings::new(2);
    let eq = insert("clap:/nonexistent/eq.clap#eq", "", false);
    s.channels[0].inserts.push(eq.clone());
    let id = channel_chain(0);
    let fault = Fault {
        why: "no such file".into(),
        place: Some(Place::of(std::slice::from_ref(&eq), 0)),
    };
    let sig = chain_signature(1, &[eq]);
    p.failed
        .lock_ok()
        .failed(id, sig, Kind::Refused, fault, Instant::now());
    let _ = p.apply(&s, false);
    let all = p.errors();
    let e = all
        .iter()
        .find(|e| e["strip"] == strip_name(id))
        .expect("still failed");
    assert_eq!(
        (&e["index"], &e["error"]),
        (&json!(0), &json!("no such file"))
    );
    assert!(all.iter().any(|e| e["strip"] == "host"), "{all:?}");
    assert!(!p.retry_due(), "its file isn't there");
}

/// A host that stops with no plugin in use is let go of by the next look at the settings,
/// though they ask for nothing: held on to, it was said to have stopped again and again.
#[cfg(unix)]
#[test]
fn an_idle_host_that_stopped_is_let_go_of() {
    // (A program that ends at once: a host that has stopped.)
    let p = Plugins::new(idn_plugin_host::host_program_at(PathBuf::from("true")));
    let s = Settings::new(2);
    assert!(!any_wanted(&s));
    let _ = p.apply(&s, false);
    assert!(p.as_applied(&s));
    let host = Arc::new(Host::spawn(&p.program).unwrap());
    *p.current.lock_ok() = Arc::downgrade(&host);
    *p.host.lock_ok() = Some(host);
    idn_common::testing::wait_for("the host's end", Duration::from_secs(10), || p.stopped());
    assert!(!p.as_applied(&s), "the stopped host is still held");
    let _ = p.apply(&s, false);
    assert!(!p.stopped());
    assert!(p.host.lock_ok().is_none());
    assert!(p.as_applied(&s));
    // One thing said of it: that it stopped with nothing in use, not that it crashed.
    assert_eq!(
        p.last_crash().as_deref(),
        Some("the plugin host stopped with no plugin in use; it starts again with the next one")
    );
    // Nor counted as a restart (the failure watch tells of each as a failed plugin host).
    assert_eq!(*p.restarts.lock_ok(), 0);
    assert!(p.crashes.lock_ok().is_empty());
    // With a plugin in use it is a crash, with its own words, and counted.
    p.in_use.store(true, Ordering::SeqCst);
    let dead = Arc::new(Host::spawn(&p.program).unwrap());
    assert_eq!(p.why_stopped(&dead), Stop::Crashed);
    assert!(p.last_crash().unwrap().contains("crashed"));
    idn_common::testing::wait_for("the host's end", Duration::from_secs(10), || !dead.alive());
    *p.host.lock_ok() = Some(dead);
    assert!(p.reap().is_ok());
    assert_eq!(*p.restarts.lock_ok(), 1);
}

/// The state and the desk's watch don't wait for a host being started (`host` is held
/// while it does), which neither runs nor has stopped.
#[test]
fn looks_at_the_host_dont_wait_for_a_start() {
    let p = Arc::new(Plugins::new(idn_plugin_host::host_program_at(
        PathBuf::from("/nonexistent/idn-plugin-host"),
    )));
    let starting = p.host.lock_ok();
    let (tx, rx) = std::sync::mpsc::channel();
    let looker = p.clone();
    std::thread::spawn(move || tx.send((looker.running(), looker.stopped())));
    let got = rx.recv_timeout(Duration::from_secs(5));
    drop(starting);
    assert_eq!(got, Ok((false, false)));
}

/// A plugin changed whose state isn't read is said, by its place, and one the settings
/// didn't take is read again; what goes with its chain goes.
#[test]
fn a_state_not_read_is_said_and_kept_for_later() {
    let p = Plugins::new(idn_plugin_host::host_program_at(PathBuf::from(
        "/nonexistent/idn-plugin-host",
    )));
    let ins = vec![insert("clap:/a#x", "new", false)];
    p.built.lock_ok().insert(1, chain(ins));
    p.dirty.lock_ok().extend([(1, 0), (1, 7), (9, 0)]);
    let old: Vec<Value> = p
        .changed_since("not now")
        .iter()
        .map(StateOld::json)
        .collect();
    let said = json!({"strip": "channel 1", "index": 0, "name": "clap:/a#x",
        "key": "clap:/a#x", "error": "not now"});
    assert_eq!(old, [said], "those built only");
    assert_eq!(p.dirty.lock_ok().len(), 3, "still to be read");
    // Read, but the settings didn't take it: as before, and marked.
    p.dirty.lock_ok().clear();
    let r = ReadState {
        chain: 1,
        index: 0,
        key: "clap:/a#x".into(),
        state: "new".into(),
        before: "old".into(),
    };
    assert_eq!(p.not_stored(&[r], "busy").len(), 1);
    assert!(p.built.lock_ok()[&1].inserts[0].state == "old");
    assert!(p.dirty.lock_ok().contains(&(1, 0)));
    // One that failed: with the strips' errors until it is read or its chain goes.
    p.not_read((1, 0), "no room");
    p.not_read((1, 0), "no room");
    let errors = p.errors();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0]["index"], 0);
    assert!(errors[0]["error"].as_str().unwrap().contains("no room"));
    assert!(p.load_errors().is_empty());
    assert_eq!(
        p.unread.lock_ok()[&(1, 0)].waits.current(),
        Some(READ_AGAIN.0 * 2)
    );
    p.chain_gone(1);
    assert!(p.errors().is_empty());
}

/// An export's look at the host: one lost since it began fails it, one before doesn't.
#[test]
fn a_host_lost_is_told_to_the_export() {
    let p = Plugins::new(idn_plugin_host::host_program_at(PathBuf::from(
        "/nonexistent/idn-plugin-host",
    )));
    p.set_aside(1);
    let wait = Duration::from_secs(30);
    let export = p.patient(wait);
    assert_eq!(*p.patience.lock_ok(), Some(wait));
    export.check().unwrap();
    p.set_aside(1);
    assert!(export.check().unwrap_err().contains("plugin host stopped"));
    drop(export);
    assert_eq!(*p.patience.lock_ok(), None);
}

/// A chain whose plugins don't answer the desk is asked again ever more seldom, and is said
/// after a few times; an answer, or its going, ends it. (Asked each round, it held up the
/// desk's saves.)
#[test]
fn a_chain_that_does_not_answer_is_asked_seldom() {
    let p = Plugins::new(idn_plugin_host::host_program_at(PathBuf::from(
        "/nonexistent/idn-plugin-host",
    )));
    assert!(p.ask_now(3));
    p.answered(3, false);
    assert!(!p.ask_now(3) && p.ask_now(4));
    assert!(p.errors().is_empty(), "slow, so far");
    p.answered(3, false);
    p.answered(3, false);
    assert_eq!(p.errors()[0]["strip"], strip_name(3));
    assert!(p.load_errors().is_empty());
    p.answered(3, true);
    assert!(p.ask_now(3) && p.errors().is_empty());
    p.answered(3, false);
    p.chain_gone(3);
    assert!(p.ask_now(3));
}

/// A host that couldn't be started is missed while a plugin is wanted (the watch then tries
/// again), and not once none is, or the plugins were given up.
#[test]
fn a_host_that_could_not_be_started_is_missed() {
    let p = Plugins::new(idn_plugin_host::host_program_at(PathBuf::from(
        "/nonexistent/idn-plugin-host",
    )));
    assert!(!p.host_missing(), "none wanted yet");
    let mut s = Settings::new(2);
    s.channels[0].inserts.push(insert("clap:/a#x", "", false));
    let _ = p.apply(&s, false);
    assert!(p.host_missing());
    *p.given_up.lock_ok() = Some(1);
    assert!(!p.host_missing());
    *p.given_up.lock_ok() = None;
    let _ = p.apply(&Settings::new(2), false);
    assert!(!p.host_missing());
}
