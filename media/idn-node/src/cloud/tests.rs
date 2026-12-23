use super::*;
use idn_common::testing::{TempDir, wait_for};
use std::time::Duration;

/// The most a test waits for something.
const WAIT: Duration = Duration::from_secs(60);

fn put(dir: &Path, rel: &str, body: &[u8]) {
    let p = dir.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(&p, body).unwrap();
}

fn read(dir: &Path, rel: &str) -> Option<String> {
    std::fs::read_to_string(dir.join(rel)).ok()
}

/// A Node's state folder and a destination, in a folder of the test's own.
struct Machine {
    d: TempDir,
    cloud: Arc<CloudCopy>,
}

impl Machine {
    fn new(name: &str) -> Machine {
        let d = TempDir::new(name);
        for sub in ["node", "dest"] {
            std::fs::create_dir_all(d.join(sub)).unwrap();
        }
        let cloud = CloudCopy::new(&d.join("node"));
        Machine { d, cloud }
    }

    fn state(&self) -> PathBuf {
        self.d.join("node")
    }

    /// A plan to `dest`, all day, at `limit`.
    fn plan(&self, limit: &str) -> Value {
        json!({"remote": {"kind": "folder", "path": self.d.join("dest").to_string_lossy()},
            "folder": "IDN", "machine": "box", "from_hour": 0, "to_hour": 0,
            "limit": limit})
    }

    fn send(&self, v: Value) -> Result<Value, String> {
        self.cloud.handle(v.to_string().as_bytes(), Some("site"))
    }

    fn tell_desk(&self, rec: &Path) {
        self.cloud
            .told(vec![OwnFolder::recordings("desk", rec)])
            .unwrap();
    }

    /// The copy of job `job` at the destination.
    fn copy(&self, job: &str) -> PathBuf {
        self.d.join("dest/IDN").join(job).join("box/current")
    }

    fn restored(&self) -> Value {
        wait_for("the restore's end", WAIT, || {
            self.cloud.runner.restore_state()["running"].is_null()
        });
        self.cloud.runner.restore_state()["last"].clone()
    }
}

fn job_names(answer: &Value) -> Vec<String> {
    answer["backup"]["jobs"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|j| j["name"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn an_empty_library_has_nothing_to_copy() {
    let d = TempDir::new("idn-node-cloud-has");
    let media = d.join("media");
    assert!(!library_has_files(&media), "no folder");
    std::fs::create_dir_all(media.join(idn_library::META_DIR)).unwrap();
    assert!(!library_has_files(&media), "only the library's own folder");
    std::fs::write(media.join("song.mp4"), b"x").unwrap();
    assert!(library_has_files(&media));
}

/// Recordings turned on in the settings are copied from where the program that makes them
/// keeps them, wherever that is; the machine says it holds them, so it is sent the plan.
#[test]
fn recordings_turned_on_are_copied_from_where_they_are() {
    let m = Machine::new("idn-node-cloud-recordings");
    let rec = m.d.join("another disk/takes");
    put(&rec, "sunday/ch01.wav", b"sound");
    put(&rec, "sunday/ch02.wav.part", b"so");
    assert_eq!(
        m.send(json!({"status": true})).unwrap()["has"]["recordings"],
        false
    );
    m.tell_desk(&rec);
    assert_eq!(
        m.send(json!({"status": true})).unwrap()["has"]["recordings"],
        true
    );
    let sent = json!({"plan": m.plan(""), "library": true, "recordings": true, "now": true});
    let a = m.send(sent.clone()).unwrap();
    assert!(job_names(&a).contains(&"recordings-desk".to_owned()), "{a}");
    let copy = m.copy("recordings-desk");
    wait_for("the recordings' copy", WAIT, || {
        read(&copy, "sunday/ch01.wav").as_deref() == Some("sound")
    });
    assert!(!copy.join("sunday/ch02.wav.part").exists());
    // The program doesn't run at the Node's next start: known all the same.
    m.cloud.stop();
    let again = CloudCopy::new(&m.state());
    let a = again
        .handle(sent.to_string().as_bytes(), Some("site"))
        .unwrap();
    assert!(job_names(&a).contains(&"recordings-desk".to_owned()), "{a}");
    // Turned off: not copied.
    let off = json!({"plan": m.plan(""), "library": true, "recordings": false});
    let a = again
        .handle(off.to_string().as_bytes(), Some("site"))
        .unwrap();
    assert!(
        !job_names(&a).iter().any(|n| n.starts_with("recordings")),
        "{a}"
    );
}

/// Recordings turned on with nobody having said where any are: said in the status.
#[test]
fn recordings_nobody_told_of_are_said() {
    let m = Machine::new("idn-node-cloud-none-told");
    put(&m.state(), "media/song.mp4", b"x");
    let a = m
        .send(json!({"plan": m.plan(""), "library": true, "recordings": true}))
        .unwrap();
    assert_eq!(job_names(&a), ["recordings", "library"]);
    let note = a["backup"]["jobs"][0]["note"].as_str().unwrap();
    assert!(note.contains("no program on this machine"), "{note}");
}

/// The programs' settings may hold sign-ins of their own: copied only when asked for.
#[test]
fn a_programs_settings_are_copied_when_asked_for() {
    let m = Machine::new("idn-node-cloud-settings");
    let own = OwnFolder::settings("desk", &m.d.join("desk"));
    put(&own.path, "2030-01-01/desk.json", b"{}");
    m.cloud.told(vec![own]).unwrap();
    let mut v = json!({"plan": m.plan(""), "library": true, "recordings": true});
    let a = m.send(v.clone()).unwrap();
    assert_eq!(a["has"]["settings"], true);
    assert!(!job_names(&a).contains(&"settings-desk".to_owned()), "{a}");
    v["settings"] = json!(true);
    v["now"] = json!(true);
    m.send(v).unwrap();
    let copy = m.copy("settings-desk");
    wait_for("the settings' copy", WAIT, || {
        read(&copy, "2030-01-01/desk.json").is_some()
    });
}

/// Two Nodes in one process: each its own plan, copy and stop.
#[test]
fn two_nodes_in_one_process_are_apart() {
    let (a, b) = (
        Machine::new("idn-node-cloud-two-a"),
        Machine::new("idn-node-cloud-two-b"),
    );
    for m in [&a, &b] {
        let rec = m.d.join("rec");
        put(&rec, "take.wav", b"sound");
        m.tell_desk(&rec);
    }
    let on = |m: &Machine| json!({"plan": m.plan(""), "recordings": true, "now": true});
    a.send(on(&a)).unwrap();
    let s = b.send(json!({"status": true})).unwrap();
    assert!(s["backup"].is_null(), "{s}");
    b.send(on(&b)).unwrap();
    a.cloud.stop();
    wait_for("the other's copy", WAIT, || {
        read(&b.copy("recordings-desk"), "take.wav").is_some()
    });
    assert!(b.send(json!({"status": true})).unwrap()["backup"].is_object());
}

/// The plan ends with the membership: another site active, the site left, a revocation
/// seen at a look.
#[test]
fn the_plan_goes_with_the_site() {
    let m = Machine::new("idn-node-cloud-site");
    put(&m.state(), "media/song.mp4", b"x");
    let file = m.state().join(PLAN_FILE);
    let on = || json!({"plan": m.plan(""), "library": true, "recordings": false});
    let a = m.send(on()).unwrap();
    assert!(a["backup"].is_object() && file.exists());
    m.cloud.site_changed(Some("site"));
    assert!(file.exists());
    m.cloud.site_changed(Some("another"));
    assert!(!file.exists());
    m.send(on()).unwrap();
    m.cloud.forget_plan();
    let a = m.send(json!({"status": true})).unwrap();
    assert!(a["backup"].is_null() && !file.exists(), "{a}");
    m.send(on()).unwrap();
    m.cloud.set_revoked(|| true);
    m.cloud.runner.follow();
    let a = m.send(json!({"status": true})).unwrap();
    assert!(a["backup"].is_null() && !file.exists(), "{a}");
}

/// A plan kept here that can't be opened is said, with nothing of the sign-in.
#[test]
fn a_plan_that_cant_be_opened_is_said() {
    let m = Machine::new("idn-node-cloud-broken");
    let a = m.send(json!({"status": true})).unwrap();
    assert_eq!(a["plan_error"], "");
    let keep = json!({"sealed": "bm90IHNlYWxlZA==", "library": true, "site": "site"});
    std::fs::write(m.state().join(PLAN_FILE), keep.to_string()).unwrap();
    let a = m.send(json!({"status": true})).unwrap();
    let why = a["plan_error"].as_str().unwrap();
    assert!(!why.is_empty() && !why.contains("bm90"), "{why}");
    let e = m
        .send(json!({"restore": {"do": "look", "job": "library"}}))
        .unwrap_err();
    assert!(e.contains("the plan kept here"), "{e}");
}

/// A machine that holds nothing and was sent no plan to keep restores with the one that
/// comes with the restore: the folder made, the sign-in written nowhere.
#[test]
fn a_new_machine_restores_with_the_plan_it_is_handed() {
    let m = Machine::new("idn-node-cloud-new");
    let rec = m.d.join("not/there/rec");
    put(&m.copy("recordings-desk"), "a.txt", b"one");
    let look = json!({"restore": {"do": "look", "job": "recordings-desk", "as_of": null,
        "plan": m.plan("")}});
    // Nobody said where the desk's recordings go here: not guessed.
    let e = m.send(look.clone()).unwrap_err();
    assert!(e.contains("start the program"), "{e}");
    m.tell_desk(&rec);
    m.send(look).unwrap();
    let last = m.restored();
    assert_eq!(last["error"], "", "{last}");
    assert_eq!(last["preview"]["missing"], 1);
    assert!(!rec.exists(), "a look makes nothing");
    m.send(
        json!({"restore": {"do": "start", "job": "recordings-desk", "mode": "merge",
        "as_of": null, "plan": m.plan("")}}),
    )
    .unwrap();
    let last = m.restored();
    assert_eq!(last["error"], "", "{last}");
    assert_eq!(read(&rec, "a.txt").as_deref(), Some("one"));
    // Neither kept as a plan nor in what is said of the restore.
    assert!(!m.state().join(PLAN_FILE).exists());
    let place = m.d.join("dest").to_string_lossy().into_owned();
    for e in std::fs::read_dir(m.state()).unwrap() {
        let p = e.unwrap().path();
        if let Ok(text) = std::fs::read_to_string(&p) {
            assert!(!text.contains(&place), "{}: {text}", p.display());
        }
    }
    assert!(!last.to_string().contains(&place), "{last}");
}

/// The Site Manager tells a machine that holds nothing yet, again and again, that there is
/// no plan for it: a restore that came with its own goes on, and what it owes stays known;
/// one with the kept plan ends with that plan.
#[test]
fn no_plan_to_keep_doesnt_end_a_restore_that_came_with_its_own() {
    let m = Machine::new("idn-node-cloud-no-plan");
    // A file that takes the better part of an hour at the plan's speed.
    put(&m.copy("recordings-desk"), "big.bin", &vec![7u8; 256 << 10]);
    m.tell_desk(&m.d.join("rec"));
    let mut r = json!({"do": "start", "job": "recordings-desk", "mode": "merge",
        "as_of": null, "plan": m.plan("100B")});
    let none = json!({"plan": null, "library": true, "recordings": true});
    m.send(json!({ "restore": r })).unwrap();
    let owed = idn_cloud::restore::owed_file(&m.state(), "recordings-desk");
    wait_for("what it owes", WAIT, || owed.exists());
    let a = m.send(none.clone()).unwrap();
    assert_eq!(a["restore"]["running"]["do"], "start");
    assert!(owed.exists());
    m.cloud.runner.stop_restore(WAIT);
    // Stopped, and told so again: what is still owed stays known.
    m.send(none.clone()).unwrap();
    assert!(owed.exists());
    // With the kept plan: ended.
    m.send(json!({"plan": m.plan("100B"), "recordings": true}))
        .unwrap();
    r.as_object_mut().unwrap().remove("plan");
    m.send(json!({ "restore": r })).unwrap();
    m.send(none).unwrap();
    wait_for("the restore's end", WAIT, || !m.cloud.runner.restoring());
    assert_eq!(m.restored()["stopped"], true);
}

#[test]
fn a_restore_that_cant_be_done_is_refused() {
    let m = Machine::new("idn-node-cloud-refused");
    let refused = |r: Value| m.send(json!({ "restore": r })).unwrap_err();
    let e = refused(json!({"do": "look", "job": "library"}));
    assert!(e.contains("no backup plan"), "{e}");
    let plan = m.plan("");
    let e = refused(json!({"do": "look", "job": "elsewhere", "plan": plan}));
    assert!(e.contains("elsewhere"), "{e}");
    let e = refused(json!({"do": "look", "job": "library", "plan": {"machine": ""}}));
    assert!(e.contains("the plan"), "{e}");
    let e = refused(json!({"do": "start", "job": "library", "plan": plan}));
    assert!(e.contains("mode"), "{e}");
    // A library that isn't open here.
    let e = refused(json!({"do": "look", "job": "library", "plan": plan}));
    assert!(e.contains("library"), "{e}");
    // None of it began anything; a stop with none running is no error.
    let a = m.send(json!({"restore": {"do": "stop"}})).unwrap();
    assert_eq!(a["restore"], json!({"running": null, "last": null}));
}

/// A Node started again is asked how its copy does before its runner's first look: the
/// answer is of the plan it keeps (its library's job is there), not of no copy at all,
/// which a Site Manager reads as its files gone.
#[test]
fn the_first_answer_after_a_start_is_of_the_kept_plan() {
    let m = Machine::new("idn-node-cloud-first");
    put(&m.state(), "media/song.mp4", b"x");
    m.send(json!({"plan": m.plan(""), "library": true, "recordings": false}))
        .unwrap();
    m.cloud.stop();
    let again = CloudCopy::new(&m.state());
    let a = again
        .handle(json!({"status": true}).to_string().as_bytes(), Some("site"))
        .unwrap();
    assert!(job_names(&a).contains(&"library".to_owned()), "{a}");
    again.stop();
}
