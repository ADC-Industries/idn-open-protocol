use super::*;
use crate::health::FAILED;
use crate::live::{LIFT_AFTER, LiveMode};
use crate::open::Program;
use crate::speed::Limited;
use crate::{SITE_MANAGER, Scope};
use idn_common::testing::{TempDir, wait_until};
use idn_rclone::place::Calls;
use idn_rclone::testing::Stand;
use std::fs::File;
use std::sync::atomic::AtomicUsize;
use std::time::Instant;

const SOON: Duration = Duration::from_secs(10);

/// The name of the remote stood in for: what follows it is a folder here.
const STAND_IN: &str = "stand-in:";

/// An rclone stood in for: the remote is a folder here.
struct Fake {
    stand: Stand,
    limit: Mutex<String>,
    ended: AtomicBool,
}

impl Calls for Fake {
    fn call(&self, method: &str, params: &Value) -> io::Result<Value> {
        if self.ended.load(Ordering::SeqCst) {
            return Err(io::Error::new(io::ErrorKind::NotConnected, "ended"));
        }
        let mut params = params.clone();
        for k in ["fs", "srcFs", "dstFs"] {
            if let Some(at) = params[k].as_str().and_then(|f| f.strip_prefix(STAND_IN)) {
                params[k] = json!(at);
            }
        }
        self.stand.call(method, &params)
    }
}

impl Limited for Fake {
    fn limited(&self, part: &str) {
        *self.limit.lock_ok() = part.to_owned();
    }
}

impl Program for Fake {
    fn ended(&self) -> bool {
        self.ended.load(Ordering::SeqCst)
    }
    fn halt(&self) {
        self.ended.store(true, Ordering::SeqCst);
    }
}

type Started = Arc<Mutex<Vec<Arc<Fake>>>>;

/// Locations in `d`, and the stand-ins started for them.
fn storage(d: &TempDir) -> (Arc<Storage>, Started) {
    let started = Started::default();
    let all = started.clone();
    let start: Starter = Arc::new(move |_: &Path, limit: &str| {
        let f = Arc::new(Fake {
            stand: Stand {
                about: Some(json!({"total": 1000, "used": 400, "free": 600})),
                ..Stand::default()
            },
            limit: Mutex::new(limit.to_owned()),
            ended: AtomicBool::new(false),
        });
        all.lock_ok().push(f.clone());
        let p: Arc<dyn Program> = f;
        Ok(p)
    });
    let s = Storage::with(&d.join("state"), Some(start), Live::new(), None);
    (s, started)
}

fn folder(name: &str, path: &Path) -> Location {
    let remote = Remote::Folder {
        path: path.to_string_lossy().into_owned(),
        mount: None,
        create: false,
    };
    Location::new(name, remote, Scope::Machine(SITE_MANAGER.into()), "").unwrap()
}

/// A remote reached through rclone (the stand-in takes a folder here for one).
fn remote(name: &str, path: &Path, limit: &str) -> Location {
    let fs = format!("{STAND_IN}{}", path.display());
    Location::new(name, Remote::Rclone { fs }, Scope::Site, limit).unwrap()
}

fn never() -> Arc<AtomicBool> {
    Arc::default()
}

#[test]
fn a_test_says_whether_a_folder_works_and_leaves_nothing() {
    let d = TempDir::new("storage-test");
    let (s, _) = storage(&d);
    let nas = d.join("nas");
    let l = folder("NAS", &nas);
    s.locations().add(l.clone()).unwrap();
    assert_eq!(s.worst(), State::NeverUsed);
    // It isn't there; nobody uses it yet: seen, not told of.
    let told = Arc::new(Mutex::new(Vec::new()));
    let seen = told.clone();
    s.set_sink(move |e| seen.lock_ok().push(e.clone()));
    let h = s.test(&l.id).unwrap();
    assert_eq!((h.state, h.code.as_str()), (State::NotThere, "not_there"));
    assert!(told.lock_ok().is_empty() && !nas.exists());
    std::fs::create_dir(&nas).unwrap();
    let h = s.test(&l.id).unwrap();
    assert_eq!((h.state, h.error.as_str()), (State::Ok, ""));
    assert!(h.last_ok.is_some() && h.space.unwrap().total.unwrap() > 0);
    assert_eq!(std::fs::read_dir(&nas).unwrap().count(), 0, "a file left");
    assert_eq!(s.worst(), State::Ok);
    // Used now, and gone: one event, and one when it is back.
    s.set_use("media library", Some(&l.id));
    std::fs::remove_dir(&nas).unwrap();
    s.test(&l.id).unwrap();
    s.test(&l.id).unwrap();
    std::fs::create_dir(&nas).unwrap();
    s.test(&l.id).unwrap();
    s.test(&l.id).unwrap();
    let told = told.lock_ok().clone();
    let names: Vec<_> = told.iter().map(|e| e.name).collect();
    assert_eq!(names, [FAILED, FAILED]);
    assert!(told[0].fields.get("over").is_none());
    assert_eq!(told[0].fields["used_by"], json!(["media library"]));
    assert_eq!(told[0].fields["state"], "not_there");
    assert_eq!(told[1].fields["over"], true);
    assert_eq!(
        s.test("loc-none").unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
}

#[test]
fn a_share_that_isnt_mounted_is_said_so() {
    let d = TempDir::new("storage-mount");
    let (s, _) = storage(&d);
    let at = d.path().to_string_lossy().into_owned();
    let r = Remote::Folder {
        path: format!("{at}/idn"),
        mount: Some(at),
        create: true,
    };
    let l = Location::new("Share", r, Scope::Machine("x".into()), "").unwrap();
    s.locations().add(l.clone()).unwrap();
    assert_eq!(s.test(&l.id).unwrap().state, State::NotMounted);
    assert!(!d.join("idn").exists());
}

#[test]
fn a_location_through_rclone_is_used_like_any_other() {
    let d = TempDir::new("storage-rclone");
    let (s, started) = storage(&d);
    let top = d.join("remote");
    std::fs::create_dir(&top).unwrap();
    let l = remote("Share", &top, "8M");
    s.locations().add(l.clone()).unwrap();
    assert!(started.lock_ok().is_empty(), "started before it was needed");
    let a = s.open(&l.id, "IDN/site/library", never()).unwrap();
    let b = s.open(&l.id, "IDN/site/voice", never()).unwrap();
    assert_eq!(started.lock_ok().len(), 1, "one for both");
    let from = d.join("clip");
    std::fs::write(&from, b"a clip").unwrap();
    a.send(
        "a/clip.mov",
        &from,
        PutAs::default(),
        &|| true,
        &mut |_, _| true,
    )
    .unwrap();
    assert_eq!(
        std::fs::read(top.join("IDN/site/library/a/clip.mov")).unwrap(),
        b"a clip"
    );
    assert_eq!(b.size("a/clip.mov").unwrap(), None);
    let to = d.join("back");
    assert!(
        a.bring("a/clip.mov", &to, &|| true, &mut |_, _| true)
            .unwrap()
    );
    assert_eq!(std::fs::read(&to).unwrap(), b"a clip");
    // A new limit reaches the one that runs, and is no reason to open again; a new place is.
    s.locations()
        .change(&l.id, &json!({"limit": "2M", "name": "New"}))
        .unwrap();
    let f = started.lock_ok()[0].clone();
    assert!(wait_until(SOON, || *f.limit.lock_ok() == "2M"));
    assert!(!a.stale());
    let other = format!("{STAND_IN}{}", d.join("other").display());
    s.locations()
        .change(&l.id, &json!({"remote": {"fs": other}}))
        .unwrap();
    assert!(a.stale() && b.stale());
    // Ended with its last user; the next starts another.
    drop(a);
    assert!(!f.ended());
    drop(b);
    assert!(f.ended());
    let h = s.test(&l.id).unwrap();
    assert_eq!(h.state, State::Ok, "{h:?}");
    assert_eq!(h.space.unwrap().free, Some(600));
    assert_eq!(started.lock_ok().len(), 2);
    let c = s.open(&l.id, "", never()).unwrap();
    s.stop();
    assert!(c.reach("").is_err() && started.lock_ok()[2].ended());
}

#[test]
fn one_that_isnt_installed_fails_here_not_there() {
    let d = TempDir::new("storage-no-rclone");
    let start: Starter = Arc::new(|_: &Path, _: &str| {
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            idn_rclone::NOT_INSTALLED,
        ))
    });
    let s = Storage::with(&d.join("state"), Some(start), Live::new(), None);
    let l = remote("Share", d.path(), "");
    s.locations().add(l.clone()).unwrap();
    let h = s.test(&l.id).unwrap();
    assert_eq!(
        (h.state, h.code.as_str()),
        (State::Failing, "not_installed")
    );
    assert!(h.error.contains("rclone"), "{}", h.error);
}

#[test]
fn reports_of_use_make_one_event_at_each_end() {
    let d = TempDir::new("storage-report");
    let (s, _) = storage(&d);
    let l = folder("Disk", d.path());
    s.locations().add(l.clone()).unwrap();
    s.set_use("cloud copy", Some(&l.id));
    assert_eq!(s.report_ok(&l.id), None);
    // (Its room, asked for beside the use.)
    assert!(wait_until(SOON, || s.health(&l.id).space.is_some()));
    assert_eq!(s.report_failed(&l.id, &idn_rclone::place::stopped()), None);
    assert_eq!(s.health(&l.id).state, State::Ok);
    let e = told(Trouble::NotReached, "no route");
    let first = s.report_failed(&l.id, &e).unwrap();
    assert_eq!((first.name, first.level), (FAILED, "error"));
    assert_eq!(first.fields["id"], l.id.as_str());
    assert_eq!(s.report_failed(&l.id, &e), None);
    s.retry_at(&l.id, Some(5));
    assert_eq!(s.health(&l.id).next_retry, Some(5));
    assert_eq!(s.worst(), State::Failing);
    let over = s.report_ok(&l.id).unwrap();
    assert_eq!((over.name, over.level), (FAILED, "ok"));
    assert_eq!(s.report_ok(&l.id), None);
    // Not in the list: no health, no event.
    assert_eq!(s.report_failed("loc-x", &e), None);
}

/// A failure was of the sign-in and the address the location had: with another it is in no
/// known state until it is used. A new name or limit says nothing of it.
#[test]
fn another_sign_in_or_address_forgets_the_failure() {
    let d = TempDir::new("storage-corrected");
    let (s, _) = storage(&d);
    let store = Location::from_call(
        &json!({"name": "Store", "remote": {"kind": "s3", "endpoint": "https://s3.lan",
            "access_key": "AKIDEXAMPLE1234", "secret_key": "wrong", "bucket": "idn"}}),
        SITE_MANAGER,
    )
    .unwrap();
    let disk = folder("Disk", d.path());
    for l in [&store, &disk] {
        s.locations().add(l.clone()).unwrap();
        s.set_use("media library", Some(&l.id));
    }
    let refused = told(Trouble::Refused, "SignatureDoesNotMatch");
    let state = |id: &str| s.health(id).state;
    let change = |id: &str, v: Value| s.locations().change(id, &v).unwrap();
    assert!(s.report_failed(&store.id, &refused).is_some());
    assert!(s.report_failed(&disk.id, &refused).is_some());
    change(&store.id, json!({"name": "Church store", "limit": "5M"}));
    change(&store.id, json!({"remote": {"secret_key": "wrong"}}));
    assert_eq!(state(&store.id), State::Refused);
    change(&store.id, json!({"remote": {"secret_key": "right"}}));
    let h = s.health(&store.id);
    assert_eq!(
        (h.state, h.code.as_str(), h.error.as_str()),
        (State::NeverUsed, "", "")
    );
    // (Another location's stays, until it is changed itself.)
    assert_eq!(state(&disk.id), State::Refused);
    let elsewhere = d.join("other");
    change(&disk.id, json!({"remote": {"path": elsewhere}}));
    assert_eq!(state(&disk.id), State::NeverUsed);
    // The outage is over when it works, not when it was changed.
    let over = s.report_ok(&store.id).unwrap();
    assert_eq!((over.name, &over.fields["over"]), (FAILED, &json!(true)));
    assert_eq!(state(&store.id), State::Ok);
}

/// A program that only notes what it is asked, and answers nothing.
#[derive(Default)]
struct Noted(Mutex<Vec<String>>);

impl Calls for Noted {
    fn call(&self, _: &str, params: &Value) -> io::Result<Value> {
        self.0.lock_ok().push(params.to_string());
        Err(io::Error::from(io::ErrorKind::NotConnected))
    }
}

impl Limited for Noted {
    fn limited(&self, _: &str) {}
}

impl Program for Noted {
    fn ended(&self) -> bool {
        false
    }
    fn halt(&self) {}
}

/// What a share is signed in to with once its user is a guest: the password of the user before
/// is in nothing rclone is given, nor in what a machine or a recovery file gets.
#[test]
fn a_guest_is_signed_in_without_the_password_kept_before() {
    const PASS: &str = "hunter2hunter2";
    let d = TempDir::new("storage-guest");
    let noted = Arc::new(Noted::default());
    let program = noted.clone();
    let start: Starter = Arc::new(move |_: &Path, _: &str| {
        let p: Arc<dyn Program> = program.clone();
        Ok(p)
    });
    let s = Storage::with(&d.join("state"), Some(start), Live::new(), None);
    let nas = Location::from_call(
        &json!({"name": "NAS", "remote": {"kind": "smb", "host": "nas", "user": "idn",
            "pass": PASS, "share": "media"}}),
        SITE_MANAGER,
    )
    .unwrap();
    s.locations().add(nas.clone()).unwrap();
    let kept = idn_rclone::obscure::obscured_same(PASS);
    let asked = || {
        noted.0.lock_ok().clear();
        let o = s.open(&nas.id, "", never()).unwrap();
        assert!(o.reach("").is_err());
        noted.0.lock_ok().join("\n")
    };
    let before = asked();
    assert!(before.contains("user=idn") && before.contains(&kept));
    s.locations()
        .change(&nas.id, &json!({"remote": {"user": "guest"}}))
        .unwrap();
    let after = asked();
    assert!(after.contains("user=guest") && !after.contains(&kept));
    assert!(!after.contains("pass="), "a password is sent");
    let whole = s.locations().get(&nas.id).unwrap().to_json().to_string();
    assert!(!whole.contains(PASS), "the password is still kept");
    assert_eq!(s.list_json()["locations"][0]["has_sign_in"], false);
}

/// A feature may name a location before it is added: a state of its own till then, no failure
/// and nothing told.
#[test]
fn a_location_that_isnt_there_yet_is_said_as_that() {
    let d = TempDir::new("storage-no-location");
    let (s, _) = storage(&d);
    let l = folder("Disk", d.path());
    s.set_use("voice recordings", Some(&l.id));
    let e = told(Trouble::NotReached, "no route");
    assert_eq!(s.report_failed(&l.id, &e), None);
    let h = s.health(&l.id);
    assert_eq!((h.state, h.since), (State::NoLocation, 0));
    assert_eq!(h.used_by, ["voice recordings"]);
    assert_eq!(s.worst(), State::Ok);
    s.locations().add(l.clone()).unwrap();
    assert_eq!(s.health(&l.id).state, State::NeverUsed);
    s.test(&l.id).unwrap();
    assert_eq!(s.health(&l.id).state, State::Ok);
    // Removed though in use: so again, whatever it was before.
    s.report_failed(&l.id, &e);
    s.remove_in_use(&l.id).unwrap();
    let h = s.health(&l.id);
    assert_eq!((h.state, h.error.as_str()), (State::NoLocation, ""));
}

/// A machine takes the changed location from its site: the same there, also after a restart,
/// and one sent again as it was keeps its failure.
#[test]
fn a_corrected_sign_in_from_the_site_forgets_the_failure() {
    let d = TempDir::new("storage-corrected-site");
    let (s, _) = storage(&d);
    let nas = |pass: &str| {
        Location::from_call(
            &json!({"id": "loc-nas", "name": "NAS", "remote": {"kind": "smb", "host": "nas",
                "user": "idn", "pass": pass, "share": "media"}}),
            SITE_MANAGER,
        )
        .unwrap()
    };
    let take = |s: &Storage, pass: &str| {
        let taken = s.locations().take_site("site", vec![nas(pass)], &[]);
        assert!(taken.unwrap().own.is_empty());
    };
    take(&s, "wrong");
    s.report_failed("loc-nas", &told(Trouble::Refused, "LOGON_FAILURE"));
    drop(s);
    let (s, _) = storage(&d);
    take(&s, "wrong");
    assert_eq!(s.health("loc-nas").state, State::Refused);
    take(&s, "right");
    assert_eq!(s.health("loc-nas").state, State::NeverUsed);
}

#[test]
fn what_the_features_want_is_named_once_and_before_it_is_here() {
    let d = TempDir::new("storage-wants");
    let (s, _) = storage(&d);
    assert!(s.wants().is_empty());
    s.set_use("media library", Some("loc-b"));
    s.set_use("cloud copy", Some("loc-b"));
    s.set_use("voice recordings", Some("loc-a"));
    assert_eq!(s.wants(), ["loc-a", "loc-b"]);
    s.set_use("voice recordings", None);
    s.set_use("cloud copy", Some("loc-c"));
    assert_eq!(s.wants(), ["loc-b", "loc-c"]);
}

/// Two features of one name: one that ends leaves the other's use as it is.
#[test]
fn features_called_alike_are_told_apart() {
    let d = TempDir::new("storage-uses-alike");
    let (s, _) = storage(&d);
    s.set_use_of("media library archive (Lib)", "1", Some("loc-a"));
    s.set_use_of("media library archive (Lib)", "2", Some("loc-a"));
    assert_eq!(s.used_by("loc-a"), ["media library archive (Lib)"]);
    s.set_use_of("media library archive (Lib)", "1", None);
    assert_eq!(s.used_by("loc-a"), ["media library archive (Lib)"]);
    s.set_use_of("media library archive (Lib)", "2", None);
    assert!(s.used_by("loc-a").is_empty() && s.wants().is_empty());
}

#[test]
fn a_location_in_use_isnt_removed() {
    let d = TempDir::new("storage-remove");
    let (s, _) = storage(&d);
    let l = folder("Disk", d.path());
    s.locations().add(l.clone()).unwrap();
    s.set_use("media library", Some(&l.id));
    let e = s
        .remove(&l.id, &["Booth PC: cloud copy".into()])
        .unwrap_err()
        .to_string();
    assert!(
        e.contains("media library") && e.contains("Booth PC: cloud copy"),
        "{e}"
    );
    s.set_use("media library", None);
    s.remove(&l.id, &[]).unwrap();
    assert_eq!(s.list_json()["locations"], json!([]));
    assert_eq!(s.worst(), State::Ok);
}

/// In use, here or on another machine: another place only when that is said to be meant.
#[test]
fn a_location_in_use_isnt_taken_to_another_place() {
    let d = TempDir::new("storage-change-in-use");
    let (s, _) = storage(&d);
    let l = folder("Disk", &d.join("a"));
    s.locations().add(l.clone()).unwrap();
    let to = |at: &str, moved: Value| json!({"remote": {"path": d.join(at)}, "moved": moved});
    let change =
        |v: &Value, others: &[String]| s.change(&l.id, v, &Allowed::ANY, others).map(|_| ());
    change(&to("b", Value::Null), &[]).unwrap();
    let there = vec!["Booth PC: media library".to_owned()];
    s.set_use("cloud copy", Some(&l.id));
    for (others, says) in [(Vec::new(), "cloud copy"), (there.clone(), "Booth PC")] {
        for no in [Value::Null, json!(false)] {
            let e = change(&to("c", no), &others).unwrap_err();
            assert_eq!(crate::code_of(&e), Code::InUse, "{e}");
            assert!(e.to_string().contains(says), "{e}");
        }
        assert!(s.may_change(&l.id, &to("c", Value::Null), &others).is_err());
        assert!(s.may_change(&l.id, &to("b", Value::Null), &others).is_ok());
    }
    // `moved` is true or false, and nothing else is taken for one of them.
    let e = change(&to("c", json!("yes")), &[]).unwrap_err();
    assert_eq!(crate::code_of(&e), Code::BadRequest, "{e}");
    change(&json!({"name": "Disk 2"}), &there).unwrap();
    change(&to("c", json!(true)), &there).unwrap();
}

/// The list can't be read, then can again: a change or a removal is held to the same rules at
/// once, not only after the next look at the list. (It was made with nothing asked.)
#[test]
fn a_change_right_after_an_unread_list_is_checked_all_the_same() {
    let d = TempDir::new("storage-unread");
    let state = d.join("state");
    let l = folder("Disk", &d.join("own"));
    let (file, away) = (state.join(crate::locations::FILE), state.join("away"));
    Locations::load(&state).add(l.clone()).unwrap();
    let own = [d.join("own")];
    let by = Allowed {
        folders: Some(&own),
        ..Allowed::NO_RAW
    };
    let outside = json!({"remote": {"path": "/etc"}});
    let raw = json!({"remote": {"kind": "rclone", "fs": "nas:media"}});
    let moves = json!({"remote": {"path": d.join("own/b")}});
    // A list that was unread a moment ago each time: the look at it says there is none.
    let again = || {
        std::fs::rename(&file, &away).unwrap();
        std::fs::create_dir(&file).unwrap();
        let (s, _) = storage(&d);
        std::fs::remove_dir(&file).unwrap();
        std::fs::rename(&away, &file).unwrap();
        s.set_use("cloud copy", Some(&l.id));
        assert!(s.locations().listed(&l.id).is_none());
        s
    };
    for v in [outside, raw] {
        let e = again().change(&l.id, &v, &by, &[]).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied, "{e}");
    }
    let e = again().change(&l.id, &moves, &by, &[]).unwrap_err();
    assert_eq!(crate::code_of(&e), Code::InUse, "{e}");
    let e = again().may_change(&l.id, &moves, &[]).unwrap_err();
    assert_eq!(crate::code_of(&e), Code::InUse, "{e}");
    assert!(again().remove(&l.id, &[]).is_err());
    assert_eq!(again().remove_in_use(&l.id).unwrap(), ["cloud copy"]);
}

/// Removed though in use: not while something is on its way there; who uses it is said, what
/// is in the place stays, and one entered again under its id is theirs again.
#[test]
fn one_in_use_is_removed_when_that_is_meant() {
    let d = TempDir::new("storage-remove-in-use");
    let (s, _) = storage(&d);
    let disk = d.join("disk");
    std::fs::create_dir(&disk).unwrap();
    std::fs::write(disk.join("clip"), b"a clip").unwrap();
    let l = folder("Disk", &disk);
    s.locations().add(l.clone()).unwrap();
    s.set_use("voice recordings", Some(&l.id));
    assert!(s.remove(&l.id, &[]).is_err());
    let place = s.open(&l.id, "", never()).unwrap();
    let sending = place.sending();
    let e = s.remove_in_use(&l.id).unwrap_err();
    assert_eq!(crate::code_of(&e), Code::Busy, "{e}");
    assert!(s.locations().listed(&l.id).is_some());
    drop(sending);
    assert_eq!(s.remove_in_use(&l.id).unwrap(), ["voice recordings"]);
    assert!(place.stale() && s.locations().listed(&l.id).is_none());
    assert_eq!(std::fs::read(disk.join("clip")).unwrap(), b"a clip");
    assert_eq!(s.wants(), std::slice::from_ref(&l.id));
    let e = s.open(&l.id, "", never()).err().unwrap();
    assert_eq!(e.kind(), io::ErrorKind::NotFound, "{e}");
    let e = s.remove_in_use(&l.id).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::NotFound, "{e}");
    s.locations().add(l.clone()).unwrap();
    assert_eq!(s.used_by(&l.id), ["voice recordings"]);
    s.open(&l.id, "", never()).unwrap().reach("").unwrap();
}

#[test]
fn every_use_of_a_location_shares_its_speed_and_a_pause_holds_them() {
    let d = TempDir::new("storage-speed");
    let (s, _) = storage(&d);
    let mut l = folder("Disk", d.path());
    l.limit = "100B:off".into();
    s.locations().add(l.clone()).unwrap();
    let a = s.open(&l.id, "a", never()).unwrap();
    let b = s.open(&l.id, "b", never()).unwrap();
    // Two that send: half each. Fetching has no limit.
    let (_x, _y) = (a.sending(), b.sending());
    let waits = a.limiter().owe(50);
    assert!(waits > Duration::from_millis(900), "{waits:?}");
    assert_eq!(a.limiter_down().owe(1 << 30), Duration::ZERO);
    s.locations().change(&l.id, &json!({"limit": ""})).unwrap();
    assert!(wait_until(SOON, || b.limiter().owe(1 << 20).is_zero()));
    s.set_live(Some(LiveRule {
        mode: LiveMode::Pause,
        lift_after: LIFT_AFTER,
    }))
    .unwrap();
    assert!(wait_until(SOON, || !b.limiter().owe(1).is_zero()));
    assert!(wait_until(SOON, || !b.limiter_down().owe(1).is_zero()));
    assert_eq!(s.list_json()["live"]["mode"], "pause");
    // One under way waits, and a stop is seen meanwhile.
    let from = d.join("file");
    std::fs::write(&from, vec![7u8; 100]).unwrap();
    let stop = never();
    let c = s.open(&l.id, "c", stop.clone()).unwrap();
    let ended = std::thread::scope(|t| {
        let pieces = Arc::new(AtomicUsize::new(0));
        let n = pieces.clone();
        let from = &from;
        let sent = t.spawn(move || {
            c.send("x", from, PutAs::default(), &|| true, &mut |_, _| {
                n.fetch_add(1, Ordering::SeqCst);
                true
            })
        });
        std::thread::sleep(Duration::from_millis(300));
        assert!(!sent.is_finished() && pieces.load(Ordering::SeqCst) == 0);
        stop.store(true, Ordering::SeqCst);
        sent.join().unwrap()
    });
    assert_eq!(
        idn_rclone::place::trouble(&ended.unwrap_err()),
        Trouble::Stopped
    );
    // (Held on by the program started again, until it is told otherwise.)
    let (again, _) = storage(&d);
    assert_eq!(again.live().unwrap().mode, LiveMode::Pause);
    s.set_live(None).unwrap();
    assert!(s.live().is_none() && storage(&d).0.live().is_none());
    assert!(wait_until(SOON, || b.limiter().owe(1 << 20).is_zero()));
}

/// A file on its way keeps to its location's limit, what an earlier try fetched left out, and
/// is given up when its caller says so while it waits.
#[test]
fn a_file_on_its_way_keeps_to_the_limit() {
    let d = TempDir::new("storage-pace");
    let (s, _) = storage(&d);
    let dest = d.join("dest");
    std::fs::create_dir(&dest).unwrap();
    let mut l = folder("Disk", &dest);
    l.limit = "100K".into();
    s.locations().add(l.clone()).unwrap();
    let a = s.open(&l.id, "", never()).unwrap();
    // 50 KiB at 100 KiB a second.
    let from = d.join("small");
    std::fs::write(&from, vec![7u8; 50 << 10]).unwrap();
    let began = Instant::now();
    a.send("small", &from, PutAs::default(), &|| true, &mut |_, _| true)
        .unwrap();
    assert!(began.elapsed() >= Duration::from_millis(200));
    // Gone on from 10 MiB fetched before: only what is new counts.
    let sized = |at: &Path, n: u64| File::create(at).unwrap().set_len(n).unwrap();
    sized(&dest.join("big"), (10 << 20) + 1);
    let to = d.join("back");
    sized(&d.join("back.part"), 10 << 20);
    let began = Instant::now();
    assert!(a.bring("big", &to, &|| true, &mut |_, _| true).unwrap());
    assert!(began.elapsed() < Duration::from_secs(20));
    assert_eq!(std::fs::metadata(&to).unwrap().len(), (10 << 20) + 1);
    // Told to stop: a wait of minutes ends at once.
    let began = Instant::now();
    let go_on = || began.elapsed() < Duration::from_millis(200);
    let e = a
        .send("again", &to, PutAs::default(), &go_on, &mut |_, _| true)
        .unwrap_err();
    assert_eq!(idn_rclone::place::trouble(&e), Trouble::Stopped);
    assert!(began.elapsed() < Duration::from_secs(2));
}

#[test]
fn one_that_is_in_no_list_opens_too() {
    let d = TempDir::new("storage-inline");
    let (s, _) = storage(&d);
    let top = d.join("copy");
    std::fs::create_dir_all(top.join("IDN/site/pc")).unwrap();
    let o = s
        .open_location(&folder("Disk", &top), "IDN", never())
        .unwrap();
    assert_eq!(o.folders("site").unwrap(), ["pc"]);
    assert!(!o.stale());
    // (Nothing of it is kept.)
    assert!(!d.join("state").exists());
    assert!(
        s.open_location(&folder("Disk", &top), "../x", never())
            .is_err()
    );
}

#[test]
fn the_list_as_shown_has_no_secret() {
    let d = TempDir::new("storage-shown");
    let (s, _) = storage(&d);
    let l = Location::from_call(
        &json!({"name": "NAS", "remote": {"kind": "smb", "host": "nas", "user": "idn",
            "pass": "hunter2hunter2", "share": "media"}}),
        SITE_MANAGER,
    )
    .unwrap();
    s.locations().add(l.clone()).unwrap();
    // (An error that repeats it, too.)
    s.report_failed(
        &l.id,
        &told(Trouble::Refused, "LOGON_FAILURE for hunter2hunter2"),
    );
    let v = s.list_json();
    assert!(!v.to_string().contains("hunter2"), "{v}");
    assert_eq!(v["worst"], "refused");
    assert_eq!(v["locations"][0]["has_sign_in"], true);
    assert_eq!(v["locations"][0]["of_site"], false);
    // Its key gone: listed, and what to do is said.
    drop(s);
    std::fs::remove_file(d.join("state").join(crate::sealed::KEY_FILE)).unwrap();
    let (s, _) = storage(&d);
    let h = s.test(&l.id).unwrap();
    assert_eq!(
        (h.state, h.code.as_str()),
        (State::Refused, "sign_in_unreadable")
    );
}

#[test]
fn one_for_each_state_folder() {
    let d = TempDir::new("storage-at");
    let a = Storage::at(d.path());
    assert!(Arc::ptr_eq(&a, &Storage::at(d.path())));
    assert!(!Arc::ptr_eq(&a, &Storage::at(&d.join("other"))));
}

/// Two parts of one program (a Site Manager and a Node) that follow the same site's order:
/// what one is told, or its end, changes nothing for the other.
#[test]
fn an_order_is_of_one_state_folder_only() {
    let d = TempDir::new("storage-live-apart");
    let site = Storage::at(&d.join("site"));
    let node = Storage::at(&d.join("node"));
    let pause = Order::new(&LiveRule {
        mode: LiveMode::Pause,
        lift_after: LIFT_AFTER,
    });
    let paused = |s: &Storage| s.live().is_some_and(|l| l.mode == LiveMode::Pause);
    site.follow_live(Some(pause.clone())).unwrap();
    assert!(paused(&site) && !paused(&node));
    node.follow_live(Some(pause.clone())).unwrap();
    assert!(paused(&site) && paused(&node));
    // The Node out of the site; the Site Manager is told the same order again.
    node.follow_live(None).unwrap();
    site.follow_live(Some(pause.clone())).unwrap();
    assert!(paused(&site) && !paused(&node));
    // The Node alone let go on while the rest of the site is paused.
    let go_on = Order::go_on(pause.lifts_at);
    node.follow_live(Some(go_on)).unwrap();
    assert!(paused(&site) && !paused(&node));
    // The Site Manager ended: its order holds for nobody else, and again for its own folder.
    site.stop();
    drop(site);
    assert!(!paused(&node) && !paused(&Storage::at(&d.join("other"))));
    assert!(paused(&Storage::at(&d.join("site"))));
}

/// A location that refuses the sign-in while a removal is owed there: said when that starts,
/// not at the next tries, and again after it worked meanwhile. Any other failure isn't this.
#[test]
fn a_refused_sign_in_with_removals_owed_is_said_once() {
    let d = TempDir::new("storage-owed-refused");
    let (s, _) = storage(&d);
    let l = folder("Disk", d.path());
    s.locations().add(l.clone()).unwrap();
    let refused = told(Trouble::Refused, "oauth2: \"invalid_grant\"");
    let away = told(Trouble::NotReached, "no route");
    let failed = |e: &io::Error| s.removal_failed("voice recordings", &l.id, e);
    assert!(!failed(&away));
    assert!(failed(&refused));
    assert!(!failed(&refused) && !failed(&away));
    s.report_ok(&l.id);
    assert!(failed(&refused), "a new outage");
    s.remove_in_use(&l.id).unwrap();
    assert!(!failed(&refused), "not in the list");
}
