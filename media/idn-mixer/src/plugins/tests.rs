use super::apply::{chain_signature, merge_in_place};
use super::blame::Stop;
use super::faults::{Kind, Place};
use super::latency::{LATENCY_EVERY, LATENCY_SETTLES};
use super::*;
use serde_json::json;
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

pub(super) fn insert(key: &str, state: &str, bypass: bool) -> Insert {
    Insert {
        key: key.into(),
        name: key.into(),
        bypass,
        state: state.into(),
        sleep_when_silent: None,
    }
}

pub(super) fn chain(inserts: Vec<Insert>) -> Built {
    Built {
        channels: 2,
        inserts,
        latency: 0,
        fresh: BTreeSet::new(),
        empty: BTreeSet::new(),
        tails: Vec::new(),
    }
}

/// A chain may sleep once all its plugins' tails are over: one that reports none keeps it
/// running unless it is marked, one marked never to sleep or that sounds for ever always
/// does; one bypassed or left out isn't asked. A window open keeps it running too, and what
/// changed is told once.
#[test]
fn a_chain_sleeps_only_when_every_plugin_may() {
    let mut b = chain(vec![insert("a", "", false), insert("b", "", false)]);
    b.tails = tails_of(&json!({"tails": [1000, null]}));
    assert_eq!(b.tails, [Some(1000), None]);
    assert_eq!(b.tail(), None, "the second reports none");
    b.inserts[1].sleep_when_silent = Some(true);
    assert_eq!(b.tail(), Some(1000), "marked");
    b.tails[1] = Some(500);
    assert_eq!(b.tail(), Some(1500), "one after the other");
    b.tails[1] = Some(u32::MAX);
    assert_eq!(b.tail(), None, "for ever");
    b.inserts[1].bypass = true;
    assert_eq!(b.tail(), Some(1000), "not run");
    b.inserts[0].sleep_when_silent = Some(false);
    assert_eq!(b.tail(), None, "never to sleep");
    b.empty.insert(0);
    assert_eq!(b.tail(), Some(0), "left out");
    let p = Plugins::new(idn_plugin_host::host_program_at(PathBuf::from(
        "/nonexistent/idn-plugin-host",
    )));
    p.built.lock_ok().insert(3, b);
    p.changed.lock_ok().insert(3);
    let tails = BTreeMap::from([(3, 0)]);
    assert_eq!(p.sleepers(), (tails.clone(), BTreeSet::from([3])));
    assert_eq!(p.sleepers(), (tails, BTreeSet::new()));
    p.windows.lock_ok().insert((3, 0));
    assert!(p.sleepers().0.is_empty());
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
    // What each takes out: that plugin, or the strip's.
    let scope_of = |chain: u32| {
        let all = p.errors();
        let e = all.iter().find(|e| e["strip"] == strip_name(chain));
        e.expect("listed")["scope"].clone()
    };
    assert_eq!(scope_of(3), "plugin");
    assert_eq!(
        (scope_of(5), &load[0]["scope"]),
        (json!("strip"), &json!("strip"))
    );
    // Playing on as it was, a change of it refused: nothing is out; stuck, all of it.
    p.built
        .lock_ok()
        .insert(5, chain(vec![insert("clap:/c#z", "s0", false)]));
    assert!(scope_of(5).is_null());
    p.stuck_since.lock_ok().insert(5, Instant::now());
    assert_eq!(scope_of(5), "strip");
    // The host itself not there: every strip is without.
    p.errors.lock_ok().insert(0, "it didn't start".into());
    assert_eq!(scope_of(3), "strip");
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
    assert_eq!(p.errors()[0]["scope"], "strip");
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

/// A plugin left out of a chain that plays: listed as out alone and as a failure to load,
/// nothing asked of it (its saved state stays), its strip's others as ever; put in, all of
/// that is over.
#[test]
fn a_plugin_left_out_is_said_and_asked_nothing() {
    let p = Plugins::new(idn_plugin_host::host_program_at(PathBuf::from(
        "/nonexistent/idn-plugin-host",
    )));
    let inserts = vec![
        insert("clap:/a#x", "s0", false),
        insert("clap:/b#y", "t0", false),
    ];
    let mut with_gap = chain(inserts.clone());
    with_gap.empty.insert(1);
    p.built.lock_ok().insert(3, with_gap.clone());
    p.out((3, 1), 2, &inserts, Kind::Refused, "no such file".into());
    let all = p.errors();
    assert_eq!(
        all,
        [
            json!({"strip": strip_name(3), "error": "no such file", "index": 1,
            "name": "clap:/b#y", "key": "clap:/b#y", "scope": "plugin"})
        ]
    );
    assert_eq!(p.load_errors(), all);
    assert_eq!(p.check(3, 0), Ok(()));
    let e = p.check(3, 1).unwrap_err();
    assert!(e.contains("clap:/b#y isn't loaded"), "{e}");
    // The strip out whole for another reason: this one's scope says so too.
    p.stuck_since.lock_ok().insert(3, Instant::now());
    p.errors.lock_ok().insert(3, "stuck".into());
    assert!(p.errors().iter().all(|e| e["scope"] == "strip"));
    p.stuck_since.lock_ok().clear();
    p.errors.lock_ok().clear();
    // Fitted by an apply: out of the live chain's gaps, which others don't touch.
    let mut next = with_gap.clone();
    next.empty.clear();
    let mut live = with_gap.clone();
    merge_in_place(&mut live, &with_gap, &next, 1, None);
    assert!(live.empty.contains(&1), "not come to yet");
    merge_in_place(&mut live, &with_gap, &next, 2, Some(64));
    assert!(live.empty.is_empty());
    p.built.lock_ok().insert(3, live);
    assert!(p.errors().is_empty() && p.load_errors().is_empty());
}

/// What the host tells of its plugins' cost is listed by strip, each with its name, a strip's
/// time their sum, its late blocks beside it; figures of a chain with other plugins before
/// aren't taken for these, and a plugin left out isn't listed. All of it goes with the host.
#[test]
fn the_plugins_cost_is_listed_by_strip() {
    let p = Plugins::new(idn_plugin_host::host_program_at(PathBuf::from(
        "/nonexistent/idn-plugin-host",
    )));
    let three = vec![
        insert("clap:/a#x", "", false),
        insert("clap:/b#y", "", false),
        insert("clap:/c#z", "", false),
    ];
    let mut b = chain(three);
    b.empty.insert(1);
    p.built.lock_ok().insert(3, b);
    p.built
        .lock_ok()
        .insert(MAIN_CHAIN, chain(vec![insert("clap:/a#x", "", false)]));
    let listed = || listed_times(&p.times(), 2000.0, |chain| u64::from(chain) + 4);
    // Not told yet: the plugins, without figures.
    assert!(listed()[0]["block_us"].is_null());
    assert!(listed()[0]["plugins"][0]["block_us"].is_null());
    p.heard().event(&json!({"event": "cost", "chains": [
        {"chain": 3, "plugins": [
            {"last_us": 1.0, "mean_us": 300.0, "worst_us": 1200.0, "over": 2},
            {},
            {"last_us": 1.0, "mean_us": 100.5, "worst_us": 150.0, "over": 0}]},
        {"chain": MAIN_CHAIN, "plugins": []}]}));
    assert_eq!(
        listed(),
        [
            json!({"strip": strip_name(3), "block_us": 400.5, "load_pct": 20.0, "late_blocks": 7,
            "plugins": [
                {"index": 0, "name": "clap:/a#x", "key": "clap:/a#x", "block_us": 300.0,
                 "block_worst_us": 1200.0, "over_share": 2},
                {"index": 2, "name": "clap:/c#z", "key": "clap:/c#z", "block_us": 100.5,
                 "block_worst_us": 150.0, "over_share": 0}]}),
            json!({"strip": strip_name(MAIN_CHAIN), "block_us": null, "load_pct": null,
            "late_blocks": 1004, "plugins": [
                {"index": 0, "name": "clap:/a#x", "key": "clap:/a#x", "block_us": null,
                 "block_worst_us": null, "over_share": null}]}),
        ]
    );
    p.chain_gone(3);
    assert!(listed()[0]["block_us"].is_null());
    p.host_gone();
    assert!(p.costs.lock_ok().is_empty());
}
