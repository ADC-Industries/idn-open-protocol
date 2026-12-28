use super::*;
use crate::folders::Part;
use crate::sources::unlisted;
use idn_common::testing::{TempDir, wait_for};
use idn_rclone::Remote;
use idn_storage::{Location, Scope, THIS_MACHINE};

/// 2030-01-02 00:00:00, in seconds.
const JAN2: u64 = 21_916 * 86_400;
/// The most a test waits for something.
const WAIT: Duration = Duration::from_secs(60);

fn put(dir: &Path, rel: &str, body: &[u8], modified: u64) {
    idn_common::testing::put_file(dir, rel, body, Some(modified));
}

fn read(dir: &Path, rel: &str) -> Option<String> {
    std::fs::read_to_string(dir.join(rel)).ok()
}

/// A program whose wants and folders a test sets.
struct Stand {
    wanted: Mutex<Wanted>,
    folders: Mutex<Vec<Folder>>,
    /// How often it was asked what it wants; what it was told of.
    asked: Mutex<usize>,
    restored: Mutex<Vec<Value>>,
    checked: Mutex<Vec<(bool, Only)>>,
    left_out: Mutex<Vec<String>>,
    /// It breaks off when it is told of a restore.
    breaks: AtomicBool,
}

impl Program for Stand {
    fn wanted(&self) -> Wanted {
        *self.asked.lock_ok() += 1;
        self.wanted.lock_ok().clone()
    }
    fn folders(&self) -> Vec<Folder> {
        self.folders.lock_ok().clone()
    }
    fn leave_out(&self, job: &str) -> Vec<String> {
        match job {
            "recordings-desk" => self.left_out.lock_ok().clone(),
            _ => Vec::new(),
        }
    }
    fn restored(&self, last: &Value) {
        self.restored.lock_ok().push(last.clone());
        assert!(!self.breaks.load(Ordering::Relaxed), "a fault");
    }
    fn checked(&self, report: &Report, only: &Only) {
        self.checked.lock_ok().push((report.ok(), only.clone()));
    }
}

/// A program's folder, what it copies and where to, all in a folder of the test's own.
struct Here {
    d: TempDir,
    program: Arc<Stand>,
    runner: Runner,
}

fn recordings(dir: &Path) -> Folder {
    Folder::of_program("recordings-desk", dir.to_owned(), &[]).unwrap()
}

fn folder(path: &Path) -> Remote {
    Remote::Folder {
        path: path.to_string_lossy().into_owned(),
        mount: None,
        create: false,
    }
}

impl Here {
    fn new(name: &str) -> Here {
        Here::timed(name, Timing::default())
    }

    fn timed(name: &str, timing: Timing) -> Here {
        let d = TempDir::new(name);
        for sub in ["state", "dest", "rec"] {
            std::fs::create_dir_all(d.join(sub)).unwrap();
        }
        let program = Arc::new(Stand {
            wanted: Mutex::new(Wanted::Off),
            folders: Mutex::new(vec![recordings(&d.join("rec"))]),
            asked: Mutex::default(),
            restored: Mutex::default(),
            checked: Mutex::default(),
            left_out: Mutex::default(),
            breaks: AtomicBool::default(),
        });
        let runner = Runner::with_timing(&d.join("state"), program.clone(), timing);
        Here { d, program, runner }
    }

    /// All day, to `dest`, at `limit`.
    fn plan(&self, limit: &str) -> Plan {
        Plan {
            location: unlisted(folder(&self.d.join("dest")), limit),
            folder: "IDN".into(),
            machine: "box".into(),
            from_hour: 0,
            to_hour: 0,
            ..Default::default()
        }
    }

    fn want(&self, plan: Plan) {
        *self.program.wanted.lock_ok() = Wanted::On {
            plan: Box::new(plan),
            parts: Parts::default(),
        };
    }

    fn source(&self, limit: &str, kept_plan: bool) -> Source {
        Source {
            plan: self.plan(limit),
            job: recordings(&self.d.join("rec")).job,
            library: None,
            kept_plan,
        }
    }

    /// The desk's copy in `dest`: `a.txt` and `songs/b.txt` now, and an older
    /// `songs/b.txt` moved away by a run of 2030-01-04.
    fn a_copy(&self) {
        let base = self.d.join("dest/IDN/recordings-desk/box");
        put(&base, "current/a.txt", b"one", JAN2 - 10);
        put(&base, "current/songs/b.txt", b"two!!", JAN2 + 2 * 86_400);
        put(
            &base,
            "removed/2030-01-04/030405/songs/b.txt",
            b"2",
            JAN2 - 20,
        );
    }

    /// A copy holding one file that takes the better part of an hour at `100B`.
    fn a_slow_copy(&self) {
        let base = self.d.join("dest/IDN/recordings-desk/box");
        put(&base, "current/big.bin", &vec![7u8; 256 << 10], JAN2);
    }

    fn restore(&self, v: Value, limit: &str) -> Result<(), Refusal> {
        self.runner
            .restore(&Asked::parse(&v).unwrap(), self.source(limit, true))
    }

    /// The last restore, once none runs.
    fn restored(&self) -> Value {
        wait_for("the restore's end", WAIT, || {
            self.runner.restore_state()["running"].is_null()
        });
        self.runner.restore_state()["last"].clone()
    }

    fn job(&self) -> Value {
        self.runner.status()["jobs"][0].clone()
    }
}

fn look() -> Value {
    json!({"do": "look", "job": "recordings-desk", "as_of": null})
}

fn merge() -> Value {
    json!({"do": "start", "job": "recordings-desk", "mode": "merge", "as_of": null})
}

/// The looks alone make the copy follow: what is wanted, a folder that comes later, and
/// nothing wanted any more.
#[test]
fn the_looks_make_the_copy_follow() {
    let h = Here::timed(
        "idn-cloud-runner-looks",
        Timing {
            look: Duration::from_millis(100),
            first: Duration::ZERO,
            ..Default::default()
        },
    );
    let rec = h.d.join("rec");
    std::fs::remove_dir(&rec).unwrap();
    assert!(!h.runner.followed());
    h.want(h.plan(""));
    h.runner.begin();
    // Wanted, and not there: said, not left out without a word.
    wait_for("the folder's note", WAIT, || h.job().is_object());
    let j = h.job();
    assert_eq!(j["name"], "recordings-desk");
    assert!(j["note"].as_str().unwrap().contains("isn't there"), "{j}");
    assert!(h.runner.followed());
    // There: copied, with no word from anyone. (Put there whole: an empty folder seen
    // first would be this night's copy.)
    put(&h.d.join("made"), "take.wav", b"sound", JAN2);
    std::fs::rename(h.d.join("made"), &rec).unwrap();
    let copy = h.d.join("dest/IDN/recordings-desk/box/current");
    wait_for("the copy", WAIT, || {
        read(&copy, "take.wav").as_deref() == Some("sound")
    });
    *h.program.wanted.lock_ok() = Wanted::Off;
    wait_for("the copy's end", WAIT, || h.runner.status().is_null());
}

/// A stop ends the looks too, and nothing starts after it.
#[test]
fn nothing_starts_after_a_stop() {
    let h = Here::timed(
        "idn-cloud-runner-stop",
        Timing {
            look: Duration::from_millis(100),
            first: Duration::ZERO,
            ..Default::default()
        },
    );
    h.want(h.plan(""));
    h.runner.begin();
    wait_for("the copy's start", WAIT, || h.job().is_object());
    h.runner.stop();
    assert!(h.runner.status().is_null());
    h.runner.follow();
    h.runner.begin();
    assert!(h.runner.status().is_null());
    let e = h.restore(look(), "").unwrap_err();
    assert!(
        e.code == Code::NotRunning && e.text.contains("stopping"),
        "{e}"
    );
    let asked = *h.program.asked.lock_ok();
    h.runner.poke();
    assert!(!idn_common::testing::wait_until(
        Duration::from_millis(300),
        || *h.program.asked.lock_ok() > asked + 1
    ));
}

/// A plan that can't be used, with no copy running, is not followed: no copy isn't "none
/// wanted" until a plan that can be used was followed.
#[test]
fn a_plan_that_cant_be_used_is_not_followed_yet() {
    let h = Here::new("idn-cloud-runner-unusable");
    put(&h.d.join("rec"), "a.txt", b"one", JAN2);
    let broken = || Wanted::Broken("no storage location".into());
    *h.program.wanted.lock_ok() = broken();
    h.runner.follow();
    assert!(!h.runner.followed());
    h.want(h.plan(""));
    assert!(!h.runner.followed());
    h.runner.follow();
    assert!(h.runner.followed());
    assert!(h.job().is_object());
    // One that runs goes on, and is known.
    *h.program.wanted.lock_ok() = broken();
    h.runner.follow();
    assert!(h.runner.followed());
}

/// The plan that can't be used now leaves the copy running; a new limit of its location is
/// taken by it, another place starts it again there: at once, with no word from the program.
#[test]
fn a_plan_that_cant_be_read_stops_nothing_and_a_changed_location_is_followed() {
    let h = Here::timed(
        "idn-cloud-runner-broken",
        Timing {
            first: Duration::ZERO,
            ..Default::default()
        },
    );
    put(&h.d.join("rec"), "a.txt", b"one", JAN2);
    let locations = h.runner.storage().locations();
    let scope = Scope::Machine(THIS_MACHINE.into());
    let l = Location::new("Dest", folder(&h.d.join("dest")), scope, "").unwrap();
    locations.add(l.clone()).unwrap();
    let plan = |l: &Location| Plan {
        location: l.clone(),
        ..h.plan("")
    };
    h.want(plan(&l));
    h.runner.begin();
    wait_for("the copy", WAIT, || h.job()["last_ok"].as_u64() > Some(0));
    assert_eq!(h.runner.status()["location"], l.id.as_str());
    let health = h.runner.storage().health(&l.id);
    assert_eq!(health.state, idn_storage::State::Ok);
    let key = || {
        let c = h.runner.0.copy.lock_ok();
        c.running.as_ref().map(|(k, _)| k.clone())
    };
    let before = key();
    *h.program.wanted.lock_ok() = Wanted::Broken("sealed with another key".into());
    h.runner.follow();
    assert_eq!(key(), before);
    let changed = l.changed(&json!({"limit": "5M"})).unwrap();
    h.want(plan(&changed));
    locations.change(&l.id, &json!({"limit": "5M"})).unwrap();
    h.runner.follow();
    assert_eq!(key(), before);
    assert_eq!(h.runner.storage().speed_of(&l.id).limit(), "5M");
    // Another place under the same id.
    let other = h.d.join("other");
    std::fs::create_dir_all(&other).unwrap();
    let change = json!({"remote": {"path": other.to_string_lossy()}});
    h.want(plan(&changed.changed(&change).unwrap()));
    locations.change(&l.id, &change).unwrap();
    wait_for("the copy at the other place", WAIT, || {
        read(&other, "IDN/recordings-desk/box/current/a.txt").is_some()
    });
}

/// Two jobs that find the location out of reach make one outage of it, told once, and its
/// end once; the jobs say the failure is the location's.
#[test]
fn an_outage_of_the_location_is_told_once() {
    let h = Here::new("idn-cloud-runner-outage");
    put(&h.d.join("rec"), "a.txt", b"one", JAN2);
    put(&h.d.join("rec2"), "b.txt", b"two", JAN2);
    let second = Folder::of_program("recordings-other", h.d.join("rec2"), &[]).unwrap();
    h.program.folders.lock_ok().push(second);
    let dest = h.d.join("away");
    let scope = Scope::Machine(THIS_MACHINE.into());
    let l = Location::new("Dest", folder(&dest), scope, "").unwrap();
    let storage = h.runner.storage().clone();
    storage.locations().add(l.clone()).unwrap();
    let told: Arc<Mutex<Vec<(&'static str, bool)>>> = Arc::default();
    let tell = told.clone();
    storage.set_sink(move |e| {
        tell.lock_ok().push((e.name, e.fields["over"] == true));
    });
    h.want(Plan {
        location: l.clone(),
        ..h.plan("")
    });
    h.runner.follow();
    let jobs = |k: &str| -> Vec<Value> {
        let s = h.runner.status();
        let all = s["jobs"].as_array().unwrap().iter();
        all.map(|j| j[k].clone()).collect()
    };
    wait_for("both failures", WAIT, || {
        jobs("location_failed") == [json!(true), json!(true)]
    });
    assert!(storage.health(&l.id).state.is_bad());
    assert!(storage.health(&l.id).next_retry.is_some());
    std::fs::create_dir_all(&dest).unwrap();
    h.runner.wake();
    wait_for("both copies", WAIT, || {
        jobs("last_ok").iter().all(|t| t.as_u64() > Some(0))
    });
    assert_eq!(jobs("location_failed"), [json!(false), json!(false)]);
    let events = told.lock_ok().clone();
    assert_eq!(
        events,
        [
            (idn_storage::health::FAILED, false),
            (idn_storage::health::FAILED, true)
        ]
    );
}

/// Two programs in one process: neither's copy, restore nor stop is the other's.
#[test]
fn two_runners_share_nothing() {
    let (a, b) = (
        Here::new("idn-cloud-runner-two-a"),
        Here::new("idn-cloud-runner-two-b"),
    );
    // (The one's copy waits for its restore; the other's doesn't.)
    a.a_slow_copy();
    a.restore(merge(), "100B").unwrap();
    for h in [&a, &b] {
        put(&h.d.join("rec"), "a.txt", b"one", JAN2);
        h.want(h.plan(""));
        h.runner.follow();
    }
    assert!(a.runner.restoring() && !b.runner.restoring());
    b.restore(look(), "").unwrap();
    b.restored();
    a.runner.stop();
    assert!(a.runner.status().is_null() && !a.runner.restoring());
    b.runner.run_now();
    wait_for("the other's copy", WAIT, || b.job()["last_ok"] != 0);
}

#[test]
fn a_look_says_what_a_restore_would_do_and_is_kept() {
    let h = Here::new("idn-cloud-runner-look");
    let rec = h.d.join("rec");
    h.a_copy();
    put(&rec, "songs/b.txt", b"mine!", JAN2 + 9 * 86_400);
    h.restore(look(), "").unwrap();
    let last = h.restored();
    assert_eq!(last["do"], "look");
    assert_eq!(last["job"], "recordings-desk");
    assert!(last["mode"].is_null() && last["as_of"].is_null());
    assert!(last["stopped"] == false && last["error"] == "", "{last}");
    assert_eq!(last["preview"]["missing"], 1);
    assert_eq!(last["preview"]["differing"], 1);
    assert_eq!(last["days"], json!(["2030-01-03"]));
    assert_eq!(last["room"]["need"], 3 + 5);
    assert_eq!(last["room"]["keep_free"], engine::KEEP_FREE);
    assert!(last["preview"]["items"].is_null(), "no library's copy");
    assert!(last["done"].is_null());
    assert!(last["ended"].as_u64() >= last["started"].as_u64());
    // Nothing changed here.
    assert_eq!(read(&rec, "a.txt"), None);
    assert_eq!(read(&rec, "songs/b.txt").as_deref(), Some("mine!"));
    assert_eq!(*h.program.restored.lock_ok(), std::slice::from_ref(&last));
    // Still told after a restart, where the program ended.
    let again = Runner::new(&h.d.join("state"), h.program.clone());
    assert_eq!(
        again.restore_state(),
        json!({"running": null, "last": last})
    );
}

#[test]
fn a_merge_as_of_a_day_brings_back_that_days_files() {
    let h = Here::new("idn-cloud-runner-merge");
    let rec = h.d.join("rec");
    h.a_copy();
    put(&rec, "songs/b.txt", b"mine!", JAN2 + 9 * 86_400);
    let mut v = merge();
    v["as_of"] = json!("2030-01-02");
    h.restore(v, "").unwrap();
    let last = h.restored();
    assert_eq!(
        (&last["do"], &last["mode"]),
        (&json!("start"), &json!("merge"))
    );
    assert_eq!(last["as_of"], "2030-01-02");
    assert!(last["stopped"] == false && last["error"] == "", "{last}");
    assert_eq!(last["days"], json!([]));
    assert_eq!(last["done"]["fetched"], 2);
    assert_eq!(last["done"]["beside_count"], 1);
    assert_eq!(read(&rec, "a.txt").as_deref(), Some("one"));
    assert_eq!(read(&rec, "songs/b.txt").as_deref(), Some("mine!"));
    assert_eq!(read(&rec, "songs/b (2).txt").as_deref(), Some("2"));
    assert!(!h.runner.restoring());
}

#[test]
fn a_restore_that_cant_be_done_says_why() {
    let h = Here::new("idn-cloud-runner-none");
    h.restore(merge(), "").unwrap();
    let last = h.restored();
    assert!(
        last["error"].as_str().unwrap().contains("no copy"),
        "{last}"
    );
    assert_eq!(last["stopped"], false);
}

/// One job at a time, whatever it is, and a stop ends it with whole files only.
#[test]
fn one_job_at_a_time_and_a_stop_ends_it() {
    let h = Here::new("idn-cloud-runner-one");
    h.a_slow_copy();
    h.restore(merge(), "100B").unwrap();
    assert_eq!(h.runner.restore_state()["running"]["mode"], "merge");
    assert!(h.runner.restoring());
    for again in [merge(), look()] {
        let e = h.restore(again, "100B").unwrap_err();
        assert!(
            e.code == Code::Busy && e.text.contains("already running"),
            "{e}"
        );
    }
    let e = h.runner.check(&h.plan(""), Only::default()).unwrap_err();
    assert!(
        e.code == Code::Busy && e.text.contains("already running"),
        "{e}"
    );
    h.restore(json!({"do": "stop"}), "").unwrap();
    let last = h.restored();
    assert!(last["stopped"] == true && last["error"] == "", "{last}");
    assert!(!h.runner.restoring());
    assert_eq!(std::fs::read_dir(h.d.join("rec")).unwrap().count(), 0);
    // The next may begin: a check, which a stop of a restore leaves alone.
    let began = h.runner.check(&h.plan(""), Only::default()).unwrap();
    assert!(began > 0);
    h.runner.stop_restore(WAIT);
    wait_for("the check's end", WAIT, || {
        h.runner.check_state()["running"].is_null()
    });
    let last = h.runner.check_state()["last"].clone();
    assert_eq!(last["ok"], true, "{last}");
    assert_eq!(*h.program.checked.lock_ok(), [(true, Only::default())]);
    assert!(h.d.join("state").join(CHECK_FILE).exists());
}

/// The kept plan taken back ends a restore that uses it, not one that came with its own.
#[test]
fn a_restore_with_its_own_plan_outlives_the_kept_one() {
    let h = Here::new("idn-cloud-runner-own-plan");
    h.a_slow_copy();
    let a = Asked::parse(&merge()).unwrap();
    h.runner.restore(&a, h.source("100B", false)).unwrap();
    h.runner.stop_restore_of_kept_plan(WAIT);
    assert!(h.runner.restoring());
    h.runner.stop_restore(WAIT);
    assert!(!h.runner.restoring());
    h.runner.restore(&a, h.source("100B", true)).unwrap();
    h.runner.stop_restore_of_kept_plan(WAIT);
    assert!(!h.runner.restoring());
}

/// The copy is held while a restore runs, and stays there (nothing is torn down).
#[test]
fn the_copy_waits_for_the_restore() {
    let h = Here::new("idn-cloud-runner-held");
    h.a_slow_copy();
    h.restore(merge(), "100B").unwrap();
    let owed = engine::owed_file(&h.d.join("state"), "", "recordings-desk");
    wait_for("what it owes", WAIT, || owed.exists());
    assert!(h.runner.0.gate.held());
    h.want(h.plan(""));
    h.runner.follow();
    h.runner.run_now();
    assert!(!idn_common::testing::wait_until(
        Duration::from_millis(300),
        || h.job()["running"] == true || h.job()["last_ok"] != 0
    ));
    // (None was under way: nothing is held up, only not begun.)
    assert_eq!(h.job()["held"], false);
    // (Something to copy: an empty folder would be held back.)
    put(&h.d.join("rec"), "a.txt", b"one", JAN2);
    h.runner.stop_restore(WAIT);
    wait_for("the copy", WAIT, || h.job()["last_ok"] != 0);
    // What the restore still owes stays in the copy.
    let copy = h.d.join("dest/IDN/recordings-desk/box/current");
    assert!(copy.join("big.bin").exists());
    assert_eq!(read(&copy, "a.txt").as_deref(), Some("one"));
}

/// What a restore still owes can't be read: the job fails, nothing in the copy is moved, and
/// no restore begins; both go on once it can.
#[test]
fn nothing_is_copied_or_restored_while_what_is_owed_cant_be_read() {
    let h = Here::new("idn-cloud-runner-owed-unread");
    h.a_copy();
    put(&h.d.join("rec"), "songs/b.txt", b"two!!", JAN2 + 2 * 86_400);
    let owed = engine::owed_file(&h.d.join("state"), "", "recordings-desk");
    std::fs::create_dir(&owed).unwrap();
    let e = h.restore(merge(), "").unwrap_err();
    assert!(e.code == Code::Busy && e.text.contains("still owes"), "{e}");
    assert!(!h.runner.restoring());
    h.want(h.plan(""));
    h.runner.follow();
    wait_for("the try's end", WAIT, || {
        h.job()["failed_at"] != 0 || h.job()["last_ok"] != 0
    });
    let j = h.job();
    assert_eq!(j["last_ok"], 0, "{j}");
    assert_eq!(j["location_failed"], false, "{j}");
    assert!(
        j["last_error"].as_str().unwrap().contains("still owes"),
        "{j}"
    );
    let copy = h.d.join("dest/IDN/recordings-desk/box/current");
    assert_eq!(read(&copy, "a.txt").as_deref(), Some("one"));
    // It can be read again: the run leaves what is owed as it is in the copy.
    std::fs::remove_dir(&owed).unwrap();
    std::fs::write(&owed, r#"["a.txt"]"#).unwrap();
    h.runner.wake();
    wait_for("the copy", WAIT, || h.job()["last_ok"] != 0);
    assert_eq!(read(&copy, "a.txt").as_deref(), Some("one"));
    let j = h.job();
    assert!(j["warning"].as_str().unwrap().contains("still owes"), "{j}");
    h.restore(merge(), "").unwrap();
    assert_eq!(h.restored()["error"], "");
    assert_eq!(read(&h.d.join("rec"), "a.txt").as_deref(), Some("one"));
}

/// The list of what a restore still owes is damaged: the job isn't copied until it is
/// restored again, which goes ahead and makes the list anew.
#[test]
fn a_damaged_list_of_what_is_owed_holds_the_copy_until_the_next_restore() {
    let h = Here::new("idn-cloud-runner-owed-damaged");
    h.a_copy();
    put(&h.d.join("rec"), "songs/b.txt", b"two!!", JAN2 + 2 * 86_400);
    let owed = engine::owed_file(&h.d.join("state"), "", "recordings-desk");
    std::fs::write(&owed, r#"["a.txt", "#).unwrap();
    h.want(h.plan(""));
    h.runner.follow();
    wait_for("the try's end", WAIT, || {
        h.job()["failed_at"] != 0 || h.job()["last_ok"] != 0
    });
    let j = h.job();
    assert_eq!(j["last_ok"], 0, "{j}");
    assert!(j["last_error"].as_str().unwrap().contains("damaged"), "{j}");
    let copy = h.d.join("dest/IDN/recordings-desk/box/current");
    assert_eq!(read(&copy, "a.txt").as_deref(), Some("one"));
    h.restore(merge(), "").unwrap();
    assert_eq!(h.restored()["error"], "");
    assert_eq!(read(&h.d.join("rec"), "a.txt").as_deref(), Some("one"));
    assert!(!owed.exists());
    assert_eq!(idn_common::fsutil::set_aside_copies(&owed).len(), 1);
    h.runner.wake();
    wait_for("the copy", WAIT, || h.job()["last_ok"] != 0);
    assert_eq!(read(&copy, "a.txt").as_deref(), Some("one"));
}

/// The folders whose kind isn't wanted are not copied; those with nothing are said.
#[test]
fn only_the_kinds_wanted_are_copied() {
    let h = Here::new("idn-cloud-runner-parts");
    let settings = h.d.join("settings");
    put(&settings, "2030-01-01/desk.json", b"{}", JAN2);
    *h.program.folders.lock_ok() = vec![
        Folder::none(Part::Site, "no backups yet"),
        recordings(&h.d.join("rec")),
        Folder::of_program("settings-desk", settings, &[]).unwrap(),
    ];
    h.want(h.plan(""));
    h.runner.follow();
    let names = || -> Vec<String> {
        h.runner.status()["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|j| j["name"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(names(), ["site", "recordings-desk"]);
    assert_eq!(h.job()["note"], "no backups yet");
    *h.program.wanted.lock_ok() = Wanted::On {
        plan: Box::new(h.plan("")),
        parts: Parts {
            settings: true,
            site: false,
            ..Default::default()
        },
    };
    h.runner.follow();
    assert_eq!(names(), ["recordings-desk", "settings-desk"]);
}

/// What the program leaves out of a run isn't in its copy; the rest is.
#[test]
fn a_program_leaves_files_out_of_a_run() {
    let h = Here::new("idn-cloud-runner-left-out");
    put(&h.d.join("rec"), "1.wav", b"one", JAN2);
    put(&h.d.join("rec"), "2.wav", b"two", JAN2);
    h.program.left_out.lock_ok().push("/1.wav".into());
    h.want(h.plan(""));
    h.runner.follow();
    wait_for("the run", WAIT, || {
        h.job()["last_ok"].as_u64().is_some_and(|t| t > 0)
    });
    let copy = h.d.join("dest/IDN/recordings-desk/box/current");
    assert_eq!(read(&copy, "2.wav").as_deref(), Some("two"));
    assert_eq!(read(&copy, "1.wav"), None);
}

/// A site's backups replaced: what the restore put aside is no part of the copy after.
#[test]
fn what_a_restore_put_aside_is_left_out() {
    let h = Here::new("idn-cloud-runner-aside");
    let dir = h.d.join("backups");
    put(&dir, "site-backup-b.idnsite", b"mine!", JAN2 + 9 * 86_400);
    put(&dir, "site-backup-c.idnsite", b"c", JAN2 + 9 * 86_400);
    let copy = h.d.join("dest/IDN/site/box/current");
    put(&copy, "site-backup-a.idnsite", b"one", JAN2 - 10);
    put(&copy, "site-backup-b.idnsite", b"two!!", JAN2);
    let ask = |v: Value| {
        let from = Source {
            job: Folder::site(dir.clone()).job,
            ..h.source("", true)
        };
        h.runner.restore(&Asked::parse(&v).unwrap(), from).unwrap();
        h.restored()
    };
    let last = ask(json!({"do": "start", "job": "site", "mode": "replace"}));
    assert_eq!(last["error"], "", "{last}");
    assert_eq!(last["done"]["aside"], 2, "{last}");
    assert_eq!(
        read(&dir, "site-backup-b.idnsite").as_deref(),
        Some("two!!")
    );
    assert_eq!(read(&dir, "site-backup-c.idnsite"), None);
    assert!(dir.join(engine::REPLACED_DIR).is_dir());
    let last = ask(json!({"do": "look", "job": "site"}));
    assert_eq!(last["preview"]["only_here"], 0, "{last}");
    assert_eq!(last["preview"]["same"], 2, "{last}");
}

/// A recording a program is making in its own folder is left out of the copy until it is
/// whole, and a restore meanwhile leaves it where it is.
#[test]
fn a_recording_being_made_waits_until_it_is_whole() {
    let h = Here::new("idn-cloud-runner-growing");
    let rec = h.d.join("rec");
    let (live, whole) = (rec.join("Live [1]"), rec.join("Whole"));
    put(&rec, "Live [1]/01 Vox.wav", b"so far", JAN2);
    put(&rec, "Whole/01 Vox.wav", b"sound", JAN2);
    idn_library::recording::mark_growing(&live).unwrap();
    h.want(h.plan(""));
    h.runner.follow();
    let copy = h.d.join("dest/IDN/recordings-desk/box/current");
    wait_for("the whole one's copy", WAIT, || {
        read(&copy, "Whole/01 Vox.wav").is_some() && h.job()["last_ok"].as_u64() > Some(0)
    });
    assert!(!copy.join("Live [1]").exists());
    // A restore in place of what is here: the one being made isn't put aside as one the copy
    // doesn't have.
    std::fs::remove_dir_all(&whole).unwrap();
    let replace = json!({"do": "start", "job": "recordings-desk", "mode": "replace"});
    h.restore(replace, "").unwrap();
    let last = h.restored();
    assert_eq!(last["error"], "", "{last}");
    assert_eq!(last["done"]["aside"], 0, "{last}");
    assert!(whole.join("01 Vox.wav").is_file());
    assert!(live.join("01 Vox.wav").is_file());
    // Whole: its turn.
    idn_library::recording::clear_growing(&live).unwrap();
    h.runner.run_now();
    wait_for("the other's copy", WAIT, || {
        read(&copy, "Live [1]/01 Vox.wav").is_some()
    });
}

/// A recording begun after a restore in place of what is here was asked for, while that waited
/// for the copy under way, stays where it is; so does any file made since. What was here before
/// and the copy doesn't have is put aside.
#[test]
fn a_recording_begun_while_a_restore_waits_stays_in_its_place() {
    let h = Here::new("idn-cloud-runner-begun-since");
    let rec = h.d.join("rec");
    h.a_copy();
    put(&rec, "old.txt", b"old", 1);
    let copying = h.runner.0.gate.copy().expect("no restore holds it");
    let replace = json!({"do": "start", "job": "recordings-desk", "mode": "replace"});
    h.restore(replace, "").unwrap();
    // (Its own time an old one: the mark alone says it.)
    put(&rec, "Live/01 Vox.wav", b"so far", 1);
    idn_library::recording::mark_growing(&rec.join("Live")).unwrap();
    std::fs::write(rec.join("new.txt"), b"new").unwrap();
    drop(copying);
    let last = h.restored();
    assert_eq!(last["error"], "", "{last}");
    assert_eq!(read(&rec, "Live/01 Vox.wav").as_deref(), Some("so far"));
    assert_eq!(read(&rec, "new.txt").as_deref(), Some("new"));
    assert_eq!(read(&rec, "a.txt").as_deref(), Some("one"));
    assert!(!rec.join("old.txt").exists());
    assert_eq!(last["done"]["aside"], 1, "{last}");
    let failed = last["done"]["failed"].as_array().unwrap();
    assert_eq!(failed.len(), 1, "{last}");
    assert!(failed[0].as_str().unwrap().starts_with("new.txt: "));
}

/// What a library's copy leaves out: its recordings being written, and with its setting off
/// the videos a switcher recorded.
#[test]
fn a_librarys_settings_say_what_its_copy_leaves_out() {
    let h = Here::new("idn-cloud-runner-library-rules");
    let dir = h.d.join("library");
    put(&dir, "Recordings/cam.mp4", b"video", JAN2);
    let library = LibraryServer::open(&dir, "Lib").unwrap();
    let job = Folder::library(dir.clone()).job;
    let rules = || {
        before_run(&h.d.join("state"), "", h.program.clone())(&job)
            .unwrap()
            .rules
    };
    assert!(rules().is_empty());
    let cam = dir.join("Recordings/cam.mp4");
    idn_library::recording::mark_file_growing(&cam).unwrap();
    assert!(rules().contains(&"/Recordings/cam.mp4".to_owned()));
    idn_library::recording::clear_file_growing(&cam).unwrap();
    library.set_backup_switcher_recordings(false).unwrap();
    let left_out = rules();
    assert_eq!(left_out, idn_library::recording::switcher_excludes());
    let filter = crate::own::Filter::new(&left_out);
    for path in ["Recordings/cam.mp4", "Recordings/Sunday/cam-2.MKV"] {
        assert!(filter.excludes(path), "{path}");
    }
    for path in ["cam.mp4", "Videos/cam.mp4", "Recordings/Sunday/01 Vox.wav"] {
        assert!(!filter.excludes(path), "{path}");
    }
}

/// A library's files that are in its bucket alone are told to its copy, as its index has them:
/// of a recording its sound; none of an item in both places, or of a folder indexed in place.
#[test]
fn a_librarys_copy_is_told_what_is_in_the_bucket_alone() {
    let h = Here::new("idn-cloud-runner-in-bucket");
    let dir = h.d.join("library");
    let sha = "ab".repeat(32);
    let own = |file: &str| json!([{"file": file, "size": 8, "mtime": JAN2, "sha256": sha}]);
    let item = |n: u8, path: &str, kind: &str| {
        json!({"id": format!("{n:016x}"), "path": path, "size": 5, "mtime": JAN2,
            "sha256": sha, "kind": kind})
    };
    let mut items = [
        item(1, "a/here.mp4", "video"),
        item(2, "a/both.mp4", "video"),
        item(3, "a/away.mp4", "video"),
        item(4, "Recordings/Easter", "recording"),
    ];
    items[1]["copy"] = json!({"at": 5, "key": "Lib/both", "files": own("")});
    items[2]["archived"] = json!({"at": 5, "key": "Lib/away"});
    items[3]["archived"] = json!({"at": 5, "key": "Lib/Easter", "files": own("01 Vox.wav")});
    let index = json!({"items": items}).to_string();
    put(&dir, ".library/index.json", index.as_bytes(), JAN2);
    let job = Folder::library(dir).job;
    let left = before_run(&h.d.join("state"), "", h.program.clone())(&job).unwrap();
    let mut told = left.in_bucket;
    told.sort_by(|a, b| a.path.cmp(&b.path));
    let file = |path: &str, size| Entry {
        path: path.into(),
        size,
        modified: JAN2,
    };
    let want = [
        file("Recordings/Easter/01 Vox.wav", 8),
        file("a/away.mp4", 5),
    ];
    assert_eq!(told, want);
}

/// What a restore did is forgotten with the site it was for, over a restart too.
#[test]
fn the_last_restore_can_be_forgotten() {
    let h = Here::new("idn-cloud-runner-forget");
    h.a_copy();
    h.restore(look(), "").unwrap();
    assert_eq!(h.restored()["do"], "look");
    let state = h.d.join("state");
    assert!(state.join(RESTORE_FILE).is_file());
    h.runner.forget_restore();
    assert_eq!(h.restored(), Value::Null);
    let again = Runner::new(&state, h.program.clone());
    assert_eq!(again.restore_state()["last"], Value::Null);
    // None there: nothing to do.
    h.runner.forget_restore();
}

/// An open library restored: a file missing here comes in as an item of it, its own folder
/// in the copy is not fetched.
#[test]
fn a_library_takes_what_is_restored_as_items() {
    let h = Here::new("idn-cloud-runner-library");
    let dir = h.d.join("library");
    put(&dir, "a/here.wav", b"here", JAN2);
    let library = LibraryServer::open(&dir, "Lib").unwrap();
    let copy = h.d.join("dest/IDN/library/box/current");
    put(&copy, "a/here.wav", b"here", JAN2);
    put(&copy, "a/lost.wav", b"lost!", JAN2 - 10);
    put(&copy, ".library/facts.json", b"{}", JAN2);
    let from = Source {
        job: Folder::library(dir.clone()).job,
        library: Some(library.clone()),
        ..h.source("", true)
    };
    let asked = json!({"do": "start", "job": "library", "mode": "merge"});
    h.runner
        .restore(&Asked::parse(&asked).unwrap(), from)
        .unwrap();
    let last = h.restored();
    assert_eq!(last["error"], "", "{last}");
    assert_eq!(last["done"]["fetched"], 1, "{last}");
    assert!(library.id_of("a/lost.wav").is_some());
    assert!(!dir.join(".library/facts.json").exists());
}

/// Another machine's copy, into this one's folder; nothing begun without the room asked
/// to be left free.
#[test]
fn another_machines_copy_is_restored_where_there_is_room() {
    let h = Here::new("idn-cloud-runner-from");
    put(
        &h.d.join("dest/IDN/recordings-desk/Old PC (aa11bb)"),
        "current/a.txt",
        b"theirs",
        JAN2,
    );
    let ask = |more: Value| {
        let mut v = merge();
        v["from"] = json!("Old PC (aa11bb)");
        for (k, x) in more.as_object().unwrap() {
            v[k] = x.clone();
        }
        h.restore(v, "").unwrap();
        h.restored()
    };
    let last = ask(json!({"keep_free": u64::MAX}));
    assert!(
        last["error"].as_str().unwrap().starts_with("no room:"),
        "{last}"
    );
    assert_eq!(read(&h.d.join("rec"), "a.txt"), None);
    let last = ask(json!({"keep_free": 0}));
    assert_eq!(last["error"], "", "{last}");
    assert_eq!(last["from"], "Old PC (aa11bb)");
    assert_eq!(read(&h.d.join("rec"), "a.txt").as_deref(), Some("theirs"));
    // Its own: there is none.
    h.restore(merge(), "").unwrap();
    assert!(h.restored()["error"].as_str().unwrap().contains("no copy"));
}

/// What a destination holds is listed, and a site's newest backup fetched, with nothing
/// wanted here.
#[test]
fn a_destination_given_with_the_call_is_looked_through() {
    let h = Here::new("idn-cloud-runner-sources");
    h.a_copy();
    let site = h.d.join("dest/IDN/site/Office (aa11bb)");
    let name = "site-backup-o-1-20300102-030405.idnsite";
    put(&site, &format!("current/{name}"), b"sealed", JAN2);
    let at = json!({"remote": {"kind": "folder",
        "path": h.d.join("dest").to_string_lossy()}});
    let at = Where::parse(&at, h.runner.storage()).unwrap();
    assert_eq!(
        h.runner.sources_state(),
        json!({"running": null, "last": null})
    );
    h.runner.sources(at.clone(), Only::default()).unwrap();
    wait_for("the list", WAIT, || {
        h.runner.sources_state()["running"].is_null()
    });
    let last = h.runner.sources_state()["last"].clone();
    assert_eq!(last["error"], "", "{last}");
    assert_eq!(last["copies"][0]["kind"], "recordings");
    assert_eq!(last["copies"][0]["days"], json!(["2030-01-03"]));
    assert_eq!(last["copies"][1]["kind"], "site");
    let into = h.d.join("backups");
    let f = h
        .runner
        .site_backup(at.clone(), "Office (aa11bb)", None, &into)
        .unwrap();
    assert_eq!(f, into.join(name));
    let none = h.runner.site_backup(at, "Lobby", None, &into);
    assert_eq!(none.unwrap_err().code, Code::NotFound);
}

/// A list stopped while its store takes the connection and says nothing holds nobody up: it
/// ends at once, and so does the next one begin.
#[test]
fn a_list_of_a_silent_store_is_stopped_at_once() {
    let h = Here::new("idn-cloud-runner-silent");
    h.a_copy();
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let place = |remote: Value| {
        let v = json!({ "remote": remote });
        Where::parse(&v, h.runner.storage()).unwrap()
    };
    let store = place(json!({"kind": "s3", "provider": "Minio",
        "endpoint": format!("http://{}", silent.local_addr().unwrap()), "region": "us-east-1",
        "bucket": "copies", "path": "", "access_key": "AKIAEXAMPLEKEY7890",
        "secret_key": "s3-secret-example-0123456789"}));
    let folder = place(json!({"kind": "folder", "path": h.d.join("dest").to_string_lossy()}));
    h.runner.sources(store, Only::default()).unwrap();
    assert!(!h.runner.sources_state()["running"].is_null(), "waited for");
    let began = Instant::now();
    h.runner.stop_sources(WAIT);
    let state = h.runner.sources_state();
    assert!(state["running"].is_null(), "{state}");
    assert_eq!(state["last"]["stopped"], true);
    assert_eq!(state["last"]["error"], "");
    h.runner.sources(folder, Only::default()).unwrap();
    let took = began.elapsed();
    assert!(took < Duration::from_secs(2), "{took:?}");
    wait_for("the list", WAIT, || {
        h.runner.sources_state()["running"].is_null()
    });
    let last = h.runner.sources_state()["last"].clone();
    assert_eq!(last["stopped"], false);
    assert_eq!(last["copies"][0]["kind"], "recordings", "{last}");
}

/// A list whose place can't be made to end its answer is left behind at a stop, a few at the
/// most: nothing of what it finds later is told.
#[test]
fn a_list_that_doesnt_end_is_left_behind() {
    let h = Here::new("idn-cloud-runner-left");
    let begin = || {
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let begun = h
            .runner
            .0
            .start(What::Sources, false, None, move |_, at, _, _| {
                let _ = wait.recv();
                list_json(at, false, "late", &[])
            });
        begun.unwrap();
        go
    };
    let running = || !h.runner.sources_state()["running"].is_null();
    let mut held = Vec::new();
    for _ in 0..LISTS_LEFT_MOST {
        held.push(begin());
        let began = Instant::now();
        h.runner.stop_sources(WAIT);
        assert!(began.elapsed() < WAIT / 2, "not waited for");
        assert!(!running());
    }
    // One more keeps its place until it ends.
    let more = begin();
    h.runner.stop_sources(Duration::from_millis(50));
    assert!(running());
    // Those left behind end, and say nothing.
    drop(held);
    wait_for("their end", WAIT, || {
        h.runner.0.slot.lock_ok().left.is_empty()
    });
    assert!(running());
    let last = h.runner.sources_state()["last"].clone();
    assert!(last["stopped"] == true && last["error"] == "", "{last}");
    drop(more);
    wait_for("its end", WAIT, || !running());
}

/// Which items come first is said of a library's restore only, and refused by name for
/// ids it doesn't know.
#[test]
fn what_comes_first_is_said_of_a_librarys_restore() {
    let h = Here::new("idn-cloud-runner-first");
    let ids = |l: &[&str]| l.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    let none_runs = h.runner.restore_first(&ids(&["x"]));
    assert_eq!(none_runs.unwrap_err().code, Code::Conflict);
    let dir = h.d.join("library");
    std::fs::create_dir_all(&dir).unwrap();
    let library = LibraryServer::open(&dir, "Lib").unwrap();
    let copy = h.d.join("dest/IDN/library/box/current");
    put(&copy, "a.wav", &vec![7u8; 256 << 10], JAN2);
    put(&copy, "b.wav", &vec![7u8; 256 << 10], JAN2);
    let item = |id: &str, path: &str| {
        json!({"id": id, "path": path, "size": 256 << 10, "mtime": JAN2, "title": id,
            "tags": [], "kind": "sound"})
    };
    let index =
        json!({"items": [item("1111111111111111", "a.wav"), item("2222222222222222", "b.wav")]});
    put(
        &copy,
        ".library/index-readable.json",
        index.to_string().as_bytes(),
        JAN2,
    );
    let from = Source {
        job: Folder::library(dir.clone()).job,
        library: Some(library.clone()),
        ..h.source("100B", true)
    };
    let asked = json!({"do": "start", "job": "library", "mode": "merge"});
    h.runner
        .restore(&Asked::parse(&asked).unwrap(), from)
        .unwrap();
    wait_for("the items listed", WAIT, || {
        h.runner.restore_state()["running"]["items"]["coming"] == 2
    });
    // The file on its way, and what is here of it, before it is whole.
    let size = 256u64 << 10;
    wait_for("its bytes", WAIT, || {
        h.runner.restore_state()["running"]["now"]["bytes"] == size
    });
    let running = h.runner.restore_state()["running"].clone();
    assert_eq!(
        running["now"],
        json!({"item": "1111111111111111", "file": "a.wav", "bytes": size, "of": size})
    );
    assert_eq!(running["items"]["owed_bytes"], size);
    assert_eq!(h.runner.restore_first(&ids(&["2222222222222222"])), Ok(1));
    let e = h
        .runner
        .restore_first(&ids(&["2222222222222222", "3333333333333333"]))
        .unwrap_err();
    assert!(
        e.text.contains("3333333333333333") && !e.text.contains("2222222222222222"),
        "{e}"
    );
    assert_eq!(e.code, Code::NotFound);
    h.runner.stop_restore(WAIT);
    let last = h.runner.restore_state()["last"].clone();
    assert_eq!(last["stopped"], true);
    assert_eq!(last["items"]["here"], 0);
    // (Of a file cut short nothing is here.)
    assert_eq!(last["items"]["owed_bytes"], 2 * size);
    assert!(library.catalog().items.is_empty(), "listed no more");
}

/// A restore the program didn't outlive is told after the next start, once ended.
#[test]
fn a_restore_the_program_ended_under_is_told() {
    let d = TempDir::new("idn-cloud-runner-cut");
    let begun = json!({"do": "start", "job": "recordings-desk", "started": 5, "ended": 0});
    std::fs::write(d.join(RESTORE_FILE), begun.to_string()).unwrap();
    let last = kept_restore(&d);
    assert!(last["ended"].as_u64() > Some(0), "{last}");
    let why = last["error"].as_str().unwrap();
    assert!(why.contains("the program ended"), "{last}");
    assert_eq!(kept_restore(&d), last, "kept so");
    assert!(kept_restore(&d.join("none")).is_null());
}

/// A fault in what the program does with a restore's end leaves the next one free to begin.
#[test]
fn a_fault_in_the_program_leaves_no_job_running() {
    let h = Here::new("idn-cloud-runner-fault");
    h.a_copy();
    h.program.breaks.store(true, Ordering::Relaxed);
    h.restore(merge(), "").unwrap();
    assert_eq!(h.restored()["error"], "");
    h.program.breaks.store(false, Ordering::Relaxed);
    h.restore(look(), "").unwrap();
    assert_eq!(h.restored()["do"], "look");
}

/// A copy asked for "soon" is made on the runner's own thread: what is wanted is followed
/// first, long before the next look.
#[test]
fn a_copy_asked_for_soon_follows_first() {
    let h = Here::timed(
        "idn-cloud-runner-soon",
        Timing {
            first: Duration::from_secs(3600),
            ..Default::default()
        },
    );
    put(&h.d.join("rec"), "a.txt", b"one", JAN2);
    h.want(h.plan(""));
    h.runner.begin();
    h.runner.run_now_soon();
    wait_for("the copy", WAIT, || h.job()["last_ok"].as_u64() > Some(0));
    assert!(!h.runner.0.copy.lock_ok().now_wanted);
}
