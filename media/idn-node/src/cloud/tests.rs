use super::*;
use idn_cloud::Location;
use idn_common::testing::{TempDir, wait_for};
use std::time::Duration;

/// The id of the location the tests copy to.
const DEST: &str = "loc-dest";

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

    /// The folder `dest` as the site's storage location `dest`, with the limit `limit`.
    fn location(&self, limit: &str) -> Value {
        json!({"id": DEST, "name": "Dest", "limit": limit, "scope": "machine", "machine": "fp",
            "remote": {"kind": "folder", "path": self.d.join("dest").to_string_lossy()}})
    }

    /// The Site Manager sends this machine the location, at `limit`.
    fn has_location(&self, limit: &str) {
        let l = Location::from_json(&self.location(limit)).unwrap();
        let locations = self.cloud.here.storage.locations();
        locations.take_site("site", vec![l], &[]).unwrap();
    }

    /// A plan to that location, all day, which is here at `limit`.
    fn plan(&self, limit: &str) -> Value {
        self.has_location(limit);
        self.plan_only()
    }

    fn plan_only(&self) -> Value {
        json!({"location": DEST, "folder": "IDN", "machine": "box", "from_hour": 0,
            "to_hour": 0})
    }

    /// The same with the location whole in it, which this machine doesn't have.
    fn whole_plan(&self) -> Value {
        let mut p = self.plan_only();
        p["at"] = self.location("");
        p
    }

    fn send(&self, v: Value) -> Result<Value, Refusal> {
        self.cloud.handle(v.to_string().as_bytes(), Some("site"))
    }

    fn tell_desk(&self, rec: &Path) {
        self.cloud
            .told(vec![OwnFolder::recordings("desk", rec)], &Asker::Own)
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

/// A program's folder with the site's storage location in it is refused, and nothing is
/// written there; beside it, it is taken.
#[test]
fn a_folder_with_the_location_in_it_is_refused() {
    let m = Machine::new("idn-node-cloud-nested");
    m.send(json!({"plan": m.plan("")})).unwrap();
    let around = OwnFolder::recordings("desk", m.d.join("dest"));
    let refused = m.cloud.told(vec![around], &Asker::Own).unwrap_err();
    assert_eq!(refused.code, Code::Conflict);
    assert!(refused.text.starts_with("recordings-desk: "), "{refused}");
    assert!(m.cloud.here.told.folders().is_empty());
    let rec = m.d.join("rec");
    std::fs::create_dir_all(&rec).unwrap();
    m.tell_desk(&rec);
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
    m.cloud.told(vec![own], &Asker::Own).unwrap();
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

/// The folders go to the Site Manager this machine runs, but while this machine copies them
/// itself by a plan it was sent, and only in that one's site.
#[test]
fn the_folders_are_copied_by_one_of_the_two() {
    use idn_open_protocol::node::folders::handed_over;
    let m = Machine::new("idn-node-cloud-hand-over");
    let site = m.d.join("site");
    std::fs::create_dir_all(&site).unwrap();
    m.tell_desk(&m.d.join("rec"));
    m.cloud.hand_over(&site, false);
    assert_eq!(handed_over(&site).unwrap(), None);
    m.cloud.hand_over(&site, true);
    let handed = handed_over(&site).unwrap().expect("handed over");
    assert_eq!(handed, [OwnFolder::recordings("desk", m.d.join("rec"))]);
    m.send(json!({"plan": m.plan(""), "recordings": true}))
        .unwrap();
    m.cloud.hand_over(&site, true);
    assert_eq!(handed_over(&site).unwrap(), None);
    m.send(json!({"plan": null})).unwrap();
    m.cloud.hand_over(&site, true);
    assert!(handed_over(&site).unwrap().is_some());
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
    // In no site.
    m.send(on()).unwrap();
    m.cloud.site_changed(None);
    assert!(!file.exists());
    m.send(on()).unwrap();
    m.cloud.set_revoked(|| true);
    m.cloud.runner.follow();
    let a = m.send(json!({"status": true})).unwrap();
    assert!(a["backup"].is_null() && !file.exists(), "{a}");
}

/// A plan that can't be read as the site changes is looked at again once it can: another
/// site's goes, after a start of the Node too, the active one's stays.
#[test]
fn an_unread_plan_of_another_site_goes_once_it_is_read() {
    let m = Machine::new("idn-node-cloud-unread");
    put(&m.state(), "media/song.mp4", b"x");
    let file = m.state().join(PLAN_FILE);
    m.send(json!({"plan": m.plan(""), "library": true}))
        .unwrap();
    let plan = std::fs::read(&file).unwrap();
    // (A folder in its place: there, and no file that reads.)
    let changed_unread = |site: &str| {
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        m.cloud.site_changed(Some(site));
        assert!(matches!(m.cloud.here.kept(), Kept::Broken(_)));
        std::fs::remove_dir(&file).unwrap();
        std::fs::write(&file, &plan).unwrap();
        m.cloud.runner.follow();
    };
    changed_unread("site");
    assert!(file.exists());
    changed_unread("another");
    assert!(!file.exists());
    assert!(m.cloud.here.storage.used_by(DEST).is_empty());
    // Read again only by the next start.
    std::fs::write(&file, &plan).unwrap();
    let again = CloudCopy::new(&m.state());
    assert!(file.exists(), "whose site this is isn't known yet");
    let a = again.handle(br#"{"status": true}"#, Some("another"));
    assert!(a.unwrap()["backup"].is_null() && !file.exists());
    again.stop();
}

/// A plan kept here whose location isn't here (yet) is said, and followed once it comes; its
/// location is in use while the plan is kept.
#[test]
fn a_plan_waits_for_its_location() {
    let m = Machine::new("idn-node-cloud-broken");
    put(&m.state(), "media/song.mp4", b"x");
    let a = m.send(json!({"status": true})).unwrap();
    assert_eq!(a["plan_error"], "");
    let a = m
        .send(json!({"plan": m.plan_only(), "library": true}))
        .unwrap();
    let why = a["plan_error"].as_str().unwrap();
    assert!(why.contains(DEST) && a["backup"].is_null(), "{a}");
    let e = m
        .send(json!({"restore": {"do": "look", "job": "library"}}))
        .unwrap_err();
    assert!(e.text.contains("the plan kept here"), "{e}");
    let used = || m.cloud.here.storage.used_by(DEST);
    assert_eq!(used(), [USE]);
    m.cloud.begin(false);
    m.has_location("");
    wait_for("the copy", WAIT, || {
        read(&m.copy("library"), "song.mp4").is_some()
    });
    assert!(m.cloud.here.storage.remove(DEST, &[]).is_err(), "in use");
    m.cloud.forget_plan();
    assert!(used().is_empty());
}

/// A machine that holds nothing and was sent no plan to keep restores with the one that
/// comes with the restore: the folder made, the sign-in written nowhere.
#[test]
fn a_new_machine_restores_with_the_plan_it_is_handed() {
    let m = Machine::new("idn-node-cloud-new");
    let rec = m.d.join("not/there/rec");
    put(&m.copy("recordings-desk"), "a.txt", b"one");
    let look = json!({"restore": {"do": "look", "job": "recordings-desk", "as_of": null,
        "plan": m.whole_plan()}});
    // Nobody said where the desk's recordings go here: not guessed.
    let e = m.send(look.clone()).unwrap_err();
    assert!(e.text.contains("start the program"), "{e}");
    m.tell_desk(&rec);
    m.send(look).unwrap();
    let last = m.restored();
    assert_eq!(last["error"], "", "{last}");
    assert_eq!(last["preview"]["missing"], 1);
    assert!(!rec.exists(), "a look makes nothing");
    m.send(
        json!({"restore": {"do": "start", "job": "recordings-desk", "mode": "merge",
        "as_of": null, "plan": m.whole_plan()}}),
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
    m.cloud.forget_plan();
    assert!(m.restored().is_null());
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
    let owed = idn_cloud::restore::owed_file(&m.state(), "site", "recordings-desk");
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

/// What a stopped restore still owes outlives the plan: the machine out of its site and back in
/// it, or the backup turned off and on, the next copies leave those files as they are in the
/// copy, and say so.
#[test]
fn what_a_restore_owes_is_known_when_the_plan_comes_again() {
    let m = Machine::new("idn-node-cloud-owed-again");
    let (rec, copy) = (m.d.join("rec"), m.copy("recordings-desk"));
    // A file that takes the better part of an hour at the restore's speed.
    put(&copy, "big.bin", &vec![7u8; 256 << 10]);
    m.tell_desk(&rec);
    m.send(
        json!({"restore": {"do": "start", "job": "recordings-desk", "mode": "merge",
        "as_of": null, "plan": m.plan("100B")}}),
    )
    .unwrap();
    let owed = idn_cloud::restore::owed_file(&m.state(), "site", "recordings-desk");
    wait_for("what it owes", WAIT, || owed.exists());
    m.cloud.runner.stop_restore(WAIT);
    // A copy that takes `new` with it, to its end.
    let copied = |new: &str| {
        put(&rec, new, b"new");
        m.send(json!({"plan": m.plan(""), "library": false, "recordings": true}))
            .unwrap();
        m.cloud.runner.run_now();
        let job = || {
            let a = m.send(json!({"status": true})).unwrap();
            let jobs = a["backup"]["jobs"].as_array().cloned().unwrap_or_default();
            let ours = jobs.into_iter().find(|j| j["name"] == "recordings-desk");
            ours.unwrap_or_default()
        };
        wait_for("the copy", WAIT, || {
            let j = job();
            read(&copy, new).is_some() && j["running"] == false && j["last_ok"] != 0
        });
        assert!(copy.join("big.bin").is_file(), "after {new}");
        let j = job();
        assert!(j["warning"].as_str().unwrap().contains("big.bin"), "{j}");
    };
    copied("1.txt");
    m.cloud.site_changed(Some("another"));
    assert!(!m.state().join(PLAN_FILE).exists());
    m.cloud.site_changed(Some("site"));
    copied("2.txt");
    m.cloud.site_changed(None);
    m.cloud.site_changed(Some("site"));
    copied("3.txt");
    m.send(json!({"plan": null})).unwrap();
    assert!(!m.state().join(PLAN_FILE).exists());
    copied("4.txt");
}

#[test]
fn a_restore_that_cant_be_done_is_refused() {
    let m = Machine::new("idn-node-cloud-refused");
    let refused = |r: Value| m.send(json!({ "restore": r })).unwrap_err();
    let e = refused(json!({"do": "look", "job": "library"}));
    assert!(e.text.contains("no backup plan"), "{e}");
    let plan = m.plan("");
    let e = refused(json!({"do": "look", "job": "elsewhere", "plan": plan}));
    assert!(e.text.contains("elsewhere"), "{e}");
    let e = refused(json!({"do": "look", "job": "library", "plan": {"machine": ""}}));
    assert!(e.text.contains("the plan"), "{e}");
    let e = refused(json!({"do": "start", "job": "library", "plan": plan}));
    assert!(e.text.contains("mode"), "{e}");
    // A library that isn't open here.
    let e = refused(json!({"do": "look", "job": "library", "plan": plan}));
    assert!(e.text.contains("library"), "{e}");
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

/// A program on a machine with no site lists what a destination holds, and restores the
/// folder of a program that has not run here yet into the one it names.
#[test]
fn a_machine_with_no_site_restores_from_a_destination_it_is_given() {
    let m = Machine::new("idn-node-cloud-here-asked");
    let copy = m.d.join("dest/IDN/settings-desk/Old PC (aa11bb)/current");
    put(&copy, "desk.json", b"{}");
    let ask = |more: Value| {
        let mut v = json!({"remote": {"kind": "folder",
            "path": m.d.join("dest").to_string_lossy()}});
        for (k, x) in more.as_object().unwrap() {
            v[k] = x.clone();
        }
        m.cloud.here_asked(&v, false, &Asker::Own)
    };
    ask(json!({"op": "sources"})).unwrap();
    let state = || {
        m.cloud
            .here_asked(&json!({"op": "state"}), false, &Asker::Own)
            .unwrap()
    };
    wait_for("the list", WAIT, || state()["sources"]["running"].is_null());
    let c = state()["sources"]["last"]["copies"][0].clone();
    assert_eq!(c["machine"], "Old PC (aa11bb)", "{c}");
    assert_eq!(c["kind"], "settings");
    let to = m.d.join("new/settings");
    let start = |more: Value| {
        let mut v = json!({"op": "start", "job": "settings-desk", "mode": "merge",
            "from": "Old PC (aa11bb)", "keep_free": 0});
        for (k, x) in more.as_object().unwrap() {
            v[k] = x.clone();
        }
        ask(v)
    };
    let e = start(json!({})).unwrap_err();
    assert!(e.text.contains("(to)"), "{e}");
    assert!(start(json!({"to": m.state().join("x")})).is_err());
    assert!(start(json!({"to": to, "from": ""})).is_err());
    start(json!({ "to": to })).unwrap();
    let last = m.restored();
    assert_eq!(last["error"], "", "{last}");
    assert_eq!(read(&to, "desk.json").as_deref(), Some("{}"));
    // A Site Manager names no folder here; nothing is put first with no library's restore.
    let e = m
        .send(
            json!({"restore": {"do": "look", "job": "settings-desk", "to": to,
            "plan": m.plan("")}}),
        )
        .unwrap_err();
    assert!(e.text.contains("to:"), "{e}");
    assert!(m.send(json!({"restore_first": {"items": ["a"]}})).is_err());
    assert!(
        m.cloud
            .here_asked(&json!({"op": "go"}), false, &Asker::Own)
            .is_err()
    );
}

/// A program of another account than the Node's starts no restore, and neither lists nor looks
/// at the copies of a place, the site's by its id among them; the Node's own account does
/// all of it (an application with a Node in it), and so does an administrator.
#[cfg(unix)]
#[test]
fn another_account_has_no_file_read_or_written_by_a_path_it_names() {
    let m = Machine::new("idn-node-cloud-other-account");
    let copy = m.d.join("dest/IDN/settings-desk/Old PC (aa11bb)/current");
    put(&copy, "desk.json", b"{}");
    let mine = crate::asker::tests::this_account(m.d.path());
    let to = m.d.join("new/settings");
    let ask = |op: &str, place: Value, asker: &Asker| {
        let mut v = json!({"op": op, "job": "settings-desk", "mode": "merge",
            "from": "Old PC (aa11bb)", "keep_free": 0, "to": to});
        for (k, x) in place.as_object().unwrap() {
            v[k] = x.clone();
        }
        m.cloud.here_asked(&v, false, asker)
    };
    let folder =
        || json!({"remote": {"kind": "folder", "path": m.d.join("dest").to_string_lossy()}});
    m.has_location("");
    for op in ["sources", "preview", "start"] {
        for asker in [&mine, &Asker::Other(None)] {
            for place in [folder(), json!({ "location": DEST })] {
                let e = ask(op, place, asker).unwrap_err();
                assert_eq!(e.code, Code::NotAllowed, "{op}: {e}");
            }
        }
    }
    assert!(m.cloud.runner.sources_state()["last"].is_null() && !to.exists());
    // Nor what one of the Node's own account had listed.
    ask("sources", json!({ "location": DEST }), &Asker::Own).unwrap();
    wait_for("the list", WAIT, || {
        m.cloud.runner.sources_state()["running"].is_null()
    });
    let state = |asker: &Asker| ask("state", json!({}), asker).unwrap()["sources"]["last"].clone();
    assert!(state(&Asker::Own)["copies"].is_array());
    assert!(state(&mine).is_null());
    ask("start", folder(), &Asker::Own).unwrap();
    assert_eq!(m.restored()["error"], "");
    assert_eq!(read(&to, "desk.json").as_deref(), Some("{}"));
}

/// A folder told that leads into the Node's own state folder by the time a restore is asked
/// for: refused, nothing written.
#[cfg(unix)]
#[test]
fn a_told_folder_turned_into_a_link_is_not_restored_into() {
    let m = Machine::new("idn-node-cloud-told-link");
    let copy = m.d.join("dest/IDN/recordings-desk/box/current");
    put(&copy, "node.json", b"theirs");
    let rec = m.d.join("rec");
    std::fs::create_dir_all(&rec).unwrap();
    m.tell_desk(&rec);
    std::fs::remove_dir(&rec).unwrap();
    std::os::unix::fs::symlink(m.state(), &rec).unwrap();
    let r = json!({"do": "start", "job": "recordings-desk", "mode": "replace",
        "keep_free": 0, "plan": m.plan("")});
    let e = m.send(json!({ "restore": r })).unwrap_err();
    assert_eq!(e.code, Code::NotAllowed, "{e}");
    assert!(!m.state().join("node.json").exists());
}

/// A program names no raw rclone remote, and puts none of a recovery file's locations into
/// the list while that is the site's.
#[test]
fn a_program_names_no_raw_remote_and_keeps_nothing_in_a_site() {
    let m = Machine::new("idn-node-cloud-here-refused");
    for op in ["sources", "preview", "start"] {
        let v = json!({"op": op, "job": "settings-desk", "mode": "merge", "from": "x",
            "remote": {"kind": "rclone", "fs": ":sftp,host=h,user=u,pass=raw-pass-1:x"}});
        let e = m.cloud.here_asked(&v, false, &Asker::Own).unwrap_err();
        assert!(
            e.text.contains("raw rclone") && !e.text.contains("raw-pass-1"),
            "{e}"
        );
    }
    let old = Storage::at(&m.d.join("old"));
    let l = Location::from_json(&m.location("")).unwrap();
    old.locations().add(l).unwrap();
    let file = idn_storage::recovery::export(old.locations(), "a long passphrase").unwrap();
    let v = json!({"op": "sources", "recovery": idn_common::text::base64(&file),
        "passphrase": "a long passphrase", "keep": true});
    let e = m.cloud.here_asked(&v, true, &Asker::Own).unwrap_err();
    assert!(e.text.starts_with("keep:"), "{e}");
    assert!(m.cloud.here.storage.locations().is_empty());
    m.cloud.here_asked(&v, false, &Asker::Own).unwrap();
    wait_for("the list", WAIT, || {
        m.cloud.runner.sources_state()["running"].is_null()
    });
    assert_eq!(m.cloud.here.storage.locations().list().len(), 1);
}
