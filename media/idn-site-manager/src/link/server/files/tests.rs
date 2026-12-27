use super::*;

#[test]
fn pending_offers_count_against_the_cap() {
    let d = std::env::temp_dir().join(format!("idn-sm-files-{}", lf::new_id()));
    let cfg = Config {
        data_dir: d.clone(),
        files: FileLimits {
            store_max_gb: 1,
            ..Default::default()
        },
        ..Default::default()
    };
    let st = State::new(&cfg);
    assert_eq!(st.room(), 1 << 30);
    std::fs::create_dir_all(st.folder.dir()).unwrap();
    let p = Pending {
        fp: "ab".repeat(32),
        item: "0f".repeat(16),
        time_ms: 1,
        offer: Offer {
            id: "0f".repeat(16),
            name: "a.bin".into(),
            size: 100 << 20,
            sha256: "cd".repeat(32),
        },
        asleep: false,
    };
    let record = serde_json::to_vec(&p).unwrap();
    std::fs::write(st.offer_path(&p.offer.id), &record).unwrap();
    // (The offer's small record is in the folder too, and counted.)
    let left = (1 << 30) - (100 << 20) - record.len() as u64;
    assert_eq!(st.room(), left);
    // What its fetch holds already is counted once.
    std::fs::write(st.folder.part(&p.offer.id).unwrap(), vec![0u8; 1000]).unwrap();
    assert_eq!(st.room(), left);
    // A transfer under way holds its room: another can't take it too.
    let h = st.budget.hold(left - 10).expect("fits");
    assert_eq!(st.room(), 10);
    assert!(st.budget.hold(11).is_none());
    drop(h);
    assert_eq!(st.room(), left);
    assert_eq!(unhex16(&p.item), Some([0x0f; 16]));
    assert!(st.offered_to("x").unwrap().is_empty());
    // Per-machine limits no transfer holds go when a link ends; held ones stay.
    let held = State::semaphore(&st.serving, "m1", 2);
    let _ = State::semaphore(&st.serving, "m2", 2);
    st.prune();
    assert_eq!(st.serving.lock_ok().len(), 1);
    assert!(Arc::ptr_eq(&held, &State::semaphore(&st.serving, "m1", 2)));
    let _ = std::fs::remove_dir_all(d);
}

/// Offers of one file to many machines at once: each machine kept in its list, none
/// lost to another's write.
#[test]
fn offers_at_once_keep_every_machine() {
    let d = idn_common::testing::TempDir::new("idn-sm-files-offered");
    let st = State::new(&Config {
        data_dir: d.path().to_owned(),
        ..Default::default()
    });
    std::fs::create_dir_all(st.folder.dir()).unwrap();
    std::thread::scope(|s| {
        for t in 0..8 {
            let st = &st;
            s.spawn(move || {
                for n in 0..25 {
                    st.add_offered("f1", &format!("m{t}-{n}")).unwrap();
                }
            });
        }
    });
    let to = st.offered_to("f1").unwrap();
    assert_eq!(to.len(), 8 * 25, "every machine kept");
    // The same machine again: listed once.
    st.add_offered("f1", "m0-0").unwrap();
    assert_eq!(st.offered_to("f1").unwrap().len(), 8 * 25);
}

/// A fetch failing here (the folder's permissions, the disk) keeps the offer, and the
/// machine its copy, though of the kind the machine's refusal has; the machine's final
/// answer drops it and tells the machine.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_machines_final_answer_drops_an_offer() {
    let d = idn_common::testing::TempDir::new("idn-sm-files-final");
    let sm = SiteManager::start(Config {
        data_dir: d.path().to_owned(),
        off_site: OffSite {
            stun: Vec::new(),
            ..Default::default()
        },
        ..Default::default()
    })
    .await
    .unwrap();
    let st = &sm.0.files;
    std::fs::create_dir_all(st.folder.dir()).unwrap();
    let p = Pending {
        fp: "ab".repeat(32),
        item: "0f".repeat(16),
        time_ms: 1,
        offer: Offer {
            id: "0f".repeat(16),
            name: "a.bin".into(),
            size: 10,
            sha256: "cd".repeat(32),
        },
        asleep: false,
    };
    std::fs::write(st.offer_path(&p.offer.id), serde_json::to_vec(&p).unwrap()).unwrap();
    sm.fetch_ended(&p, Err(io::Error::from(io::ErrorKind::PermissionDenied)));
    assert!(st.pending(&p.offer.id).is_some(), "the offer is kept");
    assert!(
        sm.next_down(&p.fp).unwrap().is_none(),
        "the machine isn't told"
    );
    let refused = lf::final_answer(io::ErrorKind::PermissionDenied, "refused: no");
    sm.fetch_ended(&p, Err(refused));
    assert!(st.pending(&p.offer.id).is_none(), "the offer is dropped");
    let (_, taken) = sm.next_down(&p.fp).unwrap().expect("the machine is told");
    assert_eq!(taken.kind, lf::TAKEN);
}

/// One machine's promises are so much of the store: past it its offers are to be made again
/// later and another machine's still taken; one that never fits is refused. An offer's name is cut as it is kept. The offers waiting are
/// listed, and gone with their machine: their room is free again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_machines_promises_leave_room_for_the_others() {
    let d = idn_common::testing::TempDir::new("idn-sm-files-share");
    let sm = SiteManager::start(Config {
        data_dir: d.path().to_owned(),
        off_site: OffSite {
            stun: Vec::new(),
            ..Default::default()
        },
        files: FileLimits {
            max_gb: 1,
            store_max_gb: 4,
            ..Default::default()
        },
        ..Default::default()
    })
    .await
    .unwrap();
    let (a, b) = ("aa".repeat(32), "bb".repeat(32));
    let offer = |fp: &str, id: &str, name: &str, size: u64| {
        let o = Offer {
            id: id.to_owned(),
            name: name.to_owned(),
            size,
            sha256: "cd".repeat(32),
        };
        let body = serde_json::to_vec(&o).unwrap();
        sm.keep_offer(fp, &Item::new(wire::OP_FILE, lf::KIND, body))
    };
    let (_, room) = sm.file_limits();
    // Half of 4 GiB: two of 1 GiB, not a third.
    let gib = 1 << 30;
    let long = "n".repeat(1 << 20);
    assert_eq!(offer(&a, "a1", &long, gib), (wire::ST_OK, true));
    assert_eq!(offer(&a, "a2", "x", gib), (wire::ST_OK, true));
    assert_eq!(offer(&a, "a3", "x", gib), (wire::ST_LATER, false));
    assert_eq!(offer(&a, "a3", "x", gib + 1), (wire::ST_REFUSED, false));
    assert_eq!(sm.0.limits.over(&a), ["files_limit"]);
    assert_eq!(offer(&a, "a1", "x", gib), (wire::ST_OK, false), "again");
    assert_eq!(offer(&b, "b1", "x", gib), (wire::ST_OK, true));
    let st = &sm.0.files;
    assert!(std::fs::metadata(st.offer_path("a1")).unwrap().len() < 1024);
    std::fs::write(st.folder.part("a1").unwrap(), b"some").unwrap();
    let mut waiting: Vec<String> = sm.files_waiting().into_iter().map(|f| f.id).collect();
    waiting.sort();
    assert_eq!(waiting, ["a1", "a2", "b1"]);
    sm.machine_revoked(&a);
    assert_eq!(sm.files_waiting().len(), 1);
    assert!(!st.folder.part("a1").unwrap().exists());
    assert!(sm.file_limits().1 > room - gib - 4096, "the room is back");
    sm.shutdown().await;
}

/// A file's id is its first holder's: a machine can't take one another machine offers or
/// sent, one the application uploaded or is uploading; nor can the application take a
/// machine's. An id that leads elsewhere is no id.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_id_in_use_is_nobody_elses() {
    let d = idn_common::testing::TempDir::new("idn-sm-files-ids");
    let sm = SiteManager::start(Config {
        data_dir: d.path().to_owned(),
        off_site: OffSite {
            stun: Vec::new(),
            ..Default::default()
        },
        ..Default::default()
    })
    .await
    .unwrap();
    let (a, b) = ("aa".repeat(32), "bb".repeat(32));
    let offer = |fp: &str, id: &str| {
        let o = Offer {
            id: id.to_owned(),
            name: "x.bin".into(),
            size: 5,
            sha256: "cd".repeat(32),
        };
        let body = serde_json::to_vec(&o).unwrap();
        sm.keep_offer(fp, &Item::new(wire::OP_FILE, lf::KIND, body))
    };
    let upload = async |id: &str, bytes: &'static [u8]| {
        let body = futures::stream::iter([Ok::<_, io::Error>(bytes)]);
        sm.put_file(id, "app.bin", Some(bytes.len() as u64), body)
            .await
    };
    // Offered by A, not here yet.
    assert_eq!(offer(&a, "of-a"), (wire::ST_OK, true));
    assert_eq!(offer(&b, "of-a"), (wire::ST_REFUSED, false));
    let taken = upload("of-a", b"other").await;
    assert!(matches!(taken, Err(FileRefused::Taken)), "{taken:?}");
    assert_eq!(sm.0.files.pending("of-a").unwrap().fp, a, "still A's");
    // The application's: replaced by itself alone.
    upload("of-app", b"first").await.unwrap();
    assert_eq!(offer(&a, "of-app"), (wire::ST_REFUSED, false));
    let (path, info) = sm.file("of-app").unwrap();
    assert_eq!(info.from, None);
    assert_eq!(std::fs::read(path).unwrap(), b"first");
    let again = upload("of-app", b"second").await.unwrap();
    assert_eq!(again.size, 6);
    // One being uploaded.
    let (tx, rx) = futures::channel::mpsc::unbounded::<Result<Vec<u8>, io::Error>>();
    let me = sm.clone();
    let under_way = tokio::spawn(async move { me.put_file("under-way", "x.bin", None, rx).await });
    let until = Instant::now() + Duration::from_secs(20);
    while !sm.0.files.uploads.lock_ok().contains_key("under-way") {
        assert!(Instant::now() < until, "the upload began");
        tokio::task::yield_now().await;
    }
    assert_eq!(offer(&a, "under-way"), (wire::ST_REFUSED, false));
    tx.unbounded_send(Ok(b"whole".to_vec())).unwrap();
    drop(tx);
    assert_eq!(under_way.await.unwrap().unwrap().size, 5);
    // One a machine sent, held here.
    let st = &sm.0.files;
    let tmp = st.folder.dir().join("sent.up.part");
    std::fs::write(&tmp, b"machine").unwrap();
    let info = FileInfo {
        id: "sent".into(),
        name: "x.bin".into(),
        size: 7,
        sha256: "cd".repeat(32),
        from: Some(a.clone()),
        time_ms: 1,
    };
    st.folder.put(&tmp, &info).unwrap();
    st.index.touched("sent");
    assert_eq!(offer(&b, "sent"), (wire::ST_REFUSED, false));
    assert_eq!(offer(&a, "sent"), (wire::ST_DUPLICATE, false), "sent again");
    let taken = upload("sent", b"other").await;
    assert!(matches!(taken, Err(FileRefused::Taken)), "{taken:?}");
    // No id at all.
    for id in ["", "../of-app", "a/b", "a.b", "a b"] {
        assert_eq!(offer(&a, id), (wire::ST_REFUSED, false), "{id:?}");
        assert!(upload(id, b"other").await.is_err(), "{id:?}");
    }
    sm.shutdown().await;
}

/// A machine's files here count against its share too, until they are deleted; and the room
/// kept for a machine long away is let go, its offers kept, and asked for again when it is
/// back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_share_counts_files_kept_and_a_promise_sleeps() {
    let d = idn_common::testing::TempDir::new("idn-sm-files-asleep");
    let sm = SiteManager::start(Config {
        data_dir: d.path().to_owned(),
        off_site: OffSite {
            stun: Vec::new(),
            ..Default::default()
        },
        files: FileLimits {
            max_gb: 1,
            store_max_gb: 4,
            ..Default::default()
        },
        ..Default::default()
    })
    .await
    .unwrap();
    let st = &sm.0.files;
    let (a, b) = ("aa".repeat(32), "bb".repeat(32));
    let gib = 1u64 << 30;
    let offer = |fp: &str, id: &str| {
        let mut p = an_offer(id, gib).offer;
        p.name = "x".into();
        let body = serde_json::to_vec(&p).unwrap();
        sm.keep_offer(fp, &Item::new(wire::OP_FILE, lf::KIND, body))
    };
    // A file kept from it (its description says how large), and one offer: its half.
    let from = d.path().join("came");
    std::fs::create_dir_all(st.folder.dir()).unwrap();
    std::fs::File::create(&from).unwrap().set_len(gib).unwrap();
    let info = FileInfo {
        id: "a0".into(),
        name: "x".into(),
        size: gib,
        sha256: "cd".repeat(32),
        from: Some(a.clone()),
        time_ms: 1,
    };
    st.folder.put(&from, &info).unwrap();
    st.index.touched("a0");
    assert_eq!(offer(&a, "a1"), (wire::ST_OK, true));
    assert_eq!(offer(&a, "a2"), (wire::ST_LATER, false));
    assert!(sm.delete_file("a0").unwrap());
    assert_eq!(offer(&a, "a2"), (wire::ST_OK, true));
    // The other machine's: less than one more is left.
    assert_eq!(offer(&b, "b1"), (wire::ST_OK, true));
    let room = sm.file_limits().1;
    assert!(room < gib, "{room}");
    // Away for a day, then for long; the one online keeps its room.
    let later = |days: u64| SystemTime::now() + Duration::from_secs(days * 86_400);
    assert_eq!(st.let_sleep(later(1), |_| false), 0);
    assert_eq!(st.let_sleep(later(8), |fp| fp == b), 2);
    assert_eq!(st.let_sleep(later(8), |fp| fp == b), 0, "once");
    assert_eq!(sm.files_waiting().len(), 3, "the offers stay");
    assert!(sm.file_limits().1 > room + 2 * gib - 4096);
    // Back: room for each again, while there is.
    assert!(st.wake("a1").unwrap() && st.wake("a1").unwrap());
    assert!(sm.file_limits().1 < room + gib + 4096);
    assert!(!st.pending("a1").unwrap().asleep);
    assert!(!st.wake("gone").unwrap());
    sm.shutdown().await;
}

// ---- the folder's index

/// An offer from machine `ab…` of `size` bytes as file `id`.
fn an_offer(id: &str, size: u64) -> Pending {
    Pending {
        fp: "ab".repeat(32),
        item: "0f".repeat(16),
        time_ms: 1,
        offer: Offer {
            id: id.to_owned(),
            name: "a.bin".into(),
            size,
            sha256: "cd".repeat(32),
        },
        asleep: false,
    }
}

/// Offer `p` kept in the folder (as a machine's offer is), told to the index.
fn keep(st: &State, p: &Pending) {
    idn_common::fsutil::write_atomic(&st.offer_path(&p.offer.id), &serde_json::to_vec(p).unwrap())
        .unwrap();
    st.index.touched(&p.offer.id);
}

/// A file put in place as `id` (as an upload or a fetch keeps one), told to the index.
fn put(st: &State, id: &str, bytes: &[u8]) {
    let tmp = st
        .folder
        .dir()
        .join(format!("{id}.{}.up.part", lf::new_id()));
    std::fs::write(&tmp, bytes).unwrap();
    let info = FileInfo {
        id: id.to_owned(),
        name: "a.bin".into(),
        size: bytes.len() as u64,
        sha256: "cd".repeat(32),
        from: None,
        time_ms: 1,
    };
    st.folder.put(&tmp, &info).unwrap();
    st.index.touched(id);
}

/// `n` bytes written onto the end of the file at `path`, in place.
fn append(path: &Path, n: usize) {
    use std::io::Write as _;
    std::fs::OpenOptions::new()
        .append(true)
        .open(path)
        .unwrap()
        .write_all(&vec![5u8; n])
        .unwrap();
}

/// The index's answer is the walk's (and that answer).
#[track_caller]
fn same(st: &State) -> u64 {
    let walk = committed_in(&st.folder);
    assert_eq!(st.index.committed(), walk, "the index answers as the walk");
    walk
}

/// The index as if the folder had been still a while when last listed, at folder time
/// `stamp`: not listed again until the folder's time is another.
fn still(st: &State, stamp: Option<SystemTime>) {
    let mut k = st.index.kept.lock_ok();
    let Kept::Made(ix) = &mut *k else {
        panic!("the index is made");
    };
    ix.relist = false;
    ix.stamp = stamp;
}

/// Files kept, replaced and removed here, an offer kept, its fetch growing in place,
/// and the offer dropped: the index answers as the walk at each step, also when only
/// the names told to it are looked at.
#[test]
fn the_index_answers_as_the_walk_after_changes_here() {
    let d = idn_common::testing::TempDir::new("idn-sm-files-index");
    let st = State::new(&Config {
        data_dir: d.path().to_owned(),
        ..Default::default()
    });
    assert_eq!(same(&st), 0, "no folder yet");
    std::fs::create_dir_all(st.folder.dir()).unwrap();
    for i in 0..20 {
        put(&st, &format!("f{i}"), &vec![7u8; 100 * i]);
        same(&st);
    }
    // Replaced under the same name.
    put(&st, "f3", &[2u8; 5000]);
    same(&st);
    // An offer kept; what its fetch holds, growing in place, counted once.
    let p = an_offer(&"0f".repeat(16), 1 << 20);
    keep(&st, &p);
    let promised = same(&st);
    let part = st.folder.part(&p.offer.id).unwrap();
    std::fs::write(&part, vec![0u8; 1000]).unwrap();
    assert_eq!(same(&st), promised);
    append(&part, 4000);
    assert_eq!(same(&st), promised);
    // A file removed; the offer dropped, its part with it.
    st.folder.remove("f5").unwrap();
    st.index.touched("f5");
    same(&st);
    std::fs::remove_file(st.offer_path(&p.offer.id)).unwrap();
    st.folder.remove(&p.offer.id).unwrap();
    st.index.touched(&p.offer.id);
    same(&st);
    // Changed here, the folder's time taken as already listed: the names told to the
    // index are looked at again, and nothing else is needed.
    st.folder.remove("f7").unwrap();
    st.index.touched("f7");
    put(&st, "f8", &[3u8; 333]);
    let q = an_offer("g2", 70_000);
    keep(&st, &q);
    still(&st, folder_time(st.folder.dir()));
    same(&st);
}

/// After a stop (a crash too) the index is made again from the disk: what changed
/// while nothing ran is counted.
#[test]
fn the_index_is_made_again_from_the_disk_after_a_restart() {
    let d = idn_common::testing::TempDir::new("idn-sm-files-index-restart");
    let cfg = Config {
        data_dir: d.path().to_owned(),
        ..Default::default()
    };
    let st = State::new(&cfg);
    std::fs::create_dir_all(st.folder.dir()).unwrap();
    for i in 0..5 {
        put(&st, &format!("r{i}"), &vec![1u8; 1000 + i]);
    }
    keep(&st, &an_offer("r9", 50_000));
    let before = same(&st);
    drop(st);
    // While stopped: a file's bytes gone (its description left), a fetch's part left,
    // an upload cut off (removed at the start).
    let dir = d.path().join("files");
    std::fs::remove_file(dir.join("r1")).unwrap();
    std::fs::write(dir.join("r9.part"), vec![0u8; 20_000]).unwrap();
    std::fs::write(dir.join("r2.abc.up.part"), vec![0u8; 3000]).unwrap();
    let st = State::new(&cfg);
    assert!(!dir.join("r2.abc.up.part").exists());
    assert_eq!(
        same(&st),
        before - 1001,
        "the part counted once, r1's bytes gone"
    );
}

/// Names made, removed or replaced by another program (nothing told to the index) are
/// seen once the folder's time shows a change; a fetch's part growing in place at every
/// ask; bytes written into a kept file in place (no time shows that) at the next full
/// walk. The folder not watched (as where there is no watch).
#[test]
fn the_index_sees_changes_from_outside() {
    let d = idn_common::testing::TempDir::new("idn-sm-files-index-outside");
    let st = State::new(&Config {
        data_dir: d.path().to_owned(),
        files: FileLimits {
            index_watch: Some(false),
            ..Default::default()
        },
        ..Default::default()
    });
    let dir = st.folder.dir().to_owned();
    std::fs::create_dir_all(&dir).unwrap();
    for i in 0..10 {
        put(&st, &format!("f{i}"), &vec![7u8; 100 + i]);
    }
    same(&st);
    // Made, removed and replaced under its name by another program.
    std::fs::write(dir.join("stray.bin"), [0u8; 777]).unwrap();
    std::fs::remove_file(dir.join("f2")).unwrap();
    let tmp = dir.join("elsewhere.tmp");
    std::fs::write(&tmp, vec![9u8; 4321]).unwrap();
    std::fs::rename(&tmp, dir.join("f4")).unwrap();
    same(&st);
    // The folder's time moved on from the one last listed: listed again.
    still(&st, Some(SystemTime::UNIX_EPOCH));
    std::fs::remove_file(dir.join("stray.bin")).unwrap();
    std::fs::create_dir(dir.join("sub")).unwrap();
    std::fs::write(dir.join("sub").join("x"), [0u8; 55]).unwrap();
    same(&st);
    // An offer and its part put there by another program, the part then growing in
    // place while the folder's time says nothing new.
    let p = an_offer("g1", 10_000);
    std::fs::write(st.offer_path("g1"), serde_json::to_vec(&p).unwrap()).unwrap();
    std::fs::write(dir.join("g1.part"), [0u8; 100]).unwrap();
    same(&st);
    still(&st, folder_time(&dir));
    append(&dir.join("g1.part"), 900);
    same(&st);
    // Bytes written into a kept file in place: no time shows it, so not counted until
    // the next full walk.
    let held = st.index.committed();
    append(&dir.join("f6"), 50);
    assert_eq!(st.index.committed(), held, "not seen yet");
    assert_eq!(committed_in(&st.folder), held + 50);
    if let Kept::Made(ix) = &mut *st.index.kept.lock_ok() {
        ix.full = true;
    }
    assert_eq!(same(&st), held + 50);
}

/// A folder with more names than the index holds is walked at every ask, as before
/// the index.
#[test]
fn a_folder_with_too_many_names_is_walked() {
    let d = idn_common::testing::TempDir::new("idn-sm-files-index-many");
    let folder = Folder::new(d.path().join("files"));
    std::fs::create_dir_all(folder.dir()).unwrap();
    let ix = FolderIndex::new(
        folder.clone(),
        IndexSettings {
            names: 4,
            ..IndexSettings::of(&Config::default())
        },
        None,
    );
    let make = |i: usize| {
        std::fs::write(folder.dir().join(format!("t{i}")), vec![0u8; 10 * (i + 1)]).unwrap()
    };
    (0..3).for_each(&make);
    assert_eq!(ix.committed(), committed_in(&folder));
    assert!(matches!(*ix.kept.lock_ok(), Kept::Made(_)));
    (3..6).for_each(&make);
    assert_eq!(ix.committed(), committed_in(&folder));
    assert!(matches!(*ix.kept.lock_ok(), Kept::TooMany(_)));
    // (Nothing kept to be told.)
    ix.touched("t1");
    std::fs::remove_file(folder.dir().join("t1")).unwrap();
    assert_eq!(ix.committed(), committed_in(&folder));
    // The offers waiting: walked too.
    assert!(ix.pending_from(&"ab".repeat(32)).is_empty());
}

/// A listing of the folder that fails (the process out of descriptors) leaves the index
/// as it was: nothing taken for gone, the full walk's timer not restarted, and the
/// folder listed again (walked whole, if that one was to be) at the next ask (the
/// index was once emptied and stayed so until the next full walk).
#[test]
fn a_listing_that_fails_keeps_the_index() {
    let d = idn_common::testing::TempDir::new("idn-sm-files-index-fails");
    let st = State::new(&Config {
        data_dir: d.path().to_owned(),
        files: FileLimits {
            index_watch: Some(false),
            ..Default::default()
        },
        ..Default::default()
    });
    let dir = st.folder.dir().to_owned();
    std::fs::create_dir_all(&dir).unwrap();
    for i in 0..4 {
        put(&st, &format!("e{i}"), &vec![3u8; 500 + i]);
    }
    keep(&st, &an_offer("e9", 40_000));
    let held = same(&st);
    let fail_next = |whole: bool| {
        let mut k = st.index.kept.lock_ok();
        let Kept::Made(ix) = &mut *k else {
            panic!("the index is made");
        };
        ix.fail_lists = 1;
        ix.relist = true;
        ix.full = whole;
        ix.walked
    };
    // A listing that fails: the room and the offers as last listed.
    fail_next(false);
    assert_eq!(st.index.committed(), held, "nothing taken for gone");
    assert_eq!(same_offers(&st), 1);
    // A full walk that fails: the same, and it is still due, its timer as it was.
    let walked = fail_next(true);
    std::fs::remove_file(dir.join("e1")).unwrap();
    assert_eq!(st.index.committed(), held, "as last listed");
    let (_, walks_then, _) = walks(&st);
    {
        let k = st.index.kept.lock_ok();
        let Kept::Made(ix) = &*k else {
            panic!("the index is made");
        };
        assert!(ix.full && ix.relist && ix.walked == walked && ix.list_failed);
    }
    // The next ask walks it whole, and sees what changed meanwhile.
    assert_eq!(same(&st), held - 501);
    let (_, walks_now, _) = walks(&st);
    assert_eq!(walks_now, walks_then + 1);
    assert_eq!(same_offers(&st), 1);
}

/// The index's listings and full walks of the folder so far, and whether it is watched.
fn walks(st: &State) -> (u32, u32, bool) {
    match &*st.index.kept.lock_ok() {
        Kept::Made(ix) => (ix.lists, ix.walks, ix.watched()),
        _ => panic!("the index is made"),
    }
}

/// Whether the machine has no folder watches to give (other programs hold its whole
/// quota): a test of the watch then can't run here, and says so.
#[cfg(target_os = "linux")]
fn no_watches_left(dir: &Path) -> bool {
    match Watch::new(dir) {
        Ok(_) => false,
        Err(e) => {
            idn_common::testing::skip("host", format!("the folder can't be watched: {e}"));
            true
        }
    }
}

/// What a watch heard, given to the index.
fn heard(st: &State, got: Vec<Heard>) {
    let mut k = st.index.kept.lock_ok();
    let Kept::Made(ix) = &mut *k else {
        panic!("the index is made");
    };
    ix.take_in(got);
}

/// The index's offers waiting are the walk's (in no set order); how many.
#[track_caller]
fn same_offers(st: &State) -> usize {
    let key = |p: &Pending| serde_json::to_string(p).unwrap();
    let all = all_pending_in(&st.folder);
    let machines: HashSet<&str> = all.iter().map(|p| p.fp.as_str()).collect();
    let mut walk: Vec<String> = all.iter().map(key).collect();
    let mut ix: Vec<String> = machines
        .iter()
        .flat_map(|fp| {
            let its = st.pending_from(fp);
            assert!(its.iter().all(|p| p.fp == **fp), "only that machine's");
            its
        })
        .map(|p| key(&p))
        .collect();
    assert!(st.pending_from("no such machine").is_empty());
    walk.sort();
    ix.sort();
    assert_eq!(ix, walk, "the index's offers are the walk's");
    walk.len()
}

/// Asks until the index answers as the walk (a watch's news may come late on a loaded
/// machine), for half a minute at most; that answer.
#[cfg(target_os = "linux")]
#[track_caller]
fn soon(st: &State) -> u64 {
    let until = Instant::now() + Duration::from_secs(30);
    loop {
        let (ix, walk) = (st.index.committed(), committed_in(&st.folder));
        if ix == walk {
            return walk;
        }
        assert!(
            Instant::now() < until,
            "the index says {ix}, the walk {walk}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Each of the index's settings taken within its bounds and refused past them, naming
/// itself; a program's own values brought within them; today's values the defaults.
#[test]
fn the_index_settings_have_bounds() {
    for b in [&STILL_MS, &REWALK_S, &NAMES, &CHANGED] {
        assert_eq!(b.parse(&b.lo.to_string()).unwrap(), b.lo);
        assert_eq!(b.parse(&format!(" {} ", b.hi)).unwrap(), b.hi);
        for v in [
            (b.lo - 1).to_string(),
            (b.hi + 1).to_string(),
            "x".to_owned(),
            "-1".to_owned(),
            String::new(),
        ] {
            let e = b.parse(&v).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
            assert!(e.to_string().starts_with(b.name), "{e}");
        }
        assert_eq!(b.clamp(0), b.lo);
        assert_eq!(b.clamp(u64::MAX), b.hi);
    }
    let s = IndexSettings::of(&Config::default());
    assert_eq!(
        (s.still, s.rewalk, s.names, s.changed, s.watch),
        (STILL_FOR, REWALK, MAX_NAMES, MAX_TOUCHED, None)
    );
    let s = IndexSettings::of(&Config {
        files: FileLimits {
            index_still: Duration::ZERO,
            index_rewalk: Duration::from_secs(1 << 40),
            index_names: 1,
            index_changed: usize::MAX,
            ..Default::default()
        },
        ..Default::default()
    });
    assert_eq!(s.still, Duration::from_millis(STILL_MS.lo));
    assert_eq!(s.rewalk, Duration::from_secs(REWALK_S.hi));
    assert_eq!(s.names as u64, NAMES.lo);
    assert_eq!(s.changed as u64, CHANGED.hi);
    assert_eq!(watch_setting("auto").unwrap(), None);
    assert_eq!(watch_setting(" Auto ").unwrap(), None);
    assert_eq!(watch_setting("off").unwrap(), Some(false));
    // On: refused where there is no watch, saying so.
    match watch_setting("on") {
        Ok(v) => assert!(fw::AVAILABLE && v == Some(true)),
        Err(e) => assert!(!fw::AVAILABLE && e.to_string().contains("no folder watch")),
    }
    let e = watch_setting("sometimes").unwrap_err();
    assert!(e.to_string().starts_with("IDN_FILE_INDEX_WATCH"), "{e}");
}

/// The offers waiting come from the index, the same as a walk of the folder finds them:
/// kept and dropped here, one whose record isn't an offer, one whose name isn't an id's,
/// one whose record names another id, written by another program; watched or not.
#[test]
fn the_offers_waiting_come_from_the_index() {
    for watch in [Some(false), None] {
        let d = idn_common::testing::TempDir::new("idn-sm-files-index-offers");
        let st = State::new(&Config {
            data_dir: d.path().to_owned(),
            files: FileLimits {
                index_watch: watch,
                ..Default::default()
            },
            ..Default::default()
        });
        let dir = st.folder.dir().to_owned();
        assert_eq!(same_offers(&st), 0, "no folder yet");
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..5 {
            keep(&st, &an_offer(&format!("o{i}"), 1000 + i));
        }
        put(&st, "f1", &[1u8; 10]);
        assert_eq!(same_offers(&st), 5);
        std::fs::remove_file(st.offer_path("o2")).unwrap();
        st.index.touched("o2");
        assert_eq!(same_offers(&st), 4);
        std::fs::write(st.offer_path("bad"), b"{not json").unwrap();
        std::fs::write(
            dir.join("not an id.offer.json"),
            serde_json::to_vec(&an_offer("x", 1)).unwrap(),
        )
        .unwrap();
        std::fs::write(
            st.offer_path("o7"),
            serde_json::to_vec(&an_offer("other", 5)).unwrap(),
        )
        .unwrap();
        std::fs::write(dir.join("o1.part"), [0u8; 300]).unwrap();
        assert_eq!(same_offers(&st), 5);
        same(&st);
    }
}

/// Each machine's offers are its own, as offers come, go and change hands; one that can't be
/// read is looked at again.
#[test]
fn offers_waiting_are_kept_by_machine() {
    let d = idn_common::testing::TempDir::new("idn-sm-files-index-machines");
    let st = State::new(&Config {
        data_dir: d.path().to_owned(),
        ..Default::default()
    });
    std::fs::create_dir_all(st.folder.dir()).unwrap();
    let from = |fp: &str, id: &str| Pending {
        fp: fp.into(),
        ..an_offer(id, 10)
    };
    let ids = |fp: &str| {
        let mut v: Vec<String> = st
            .pending_from(fp)
            .into_iter()
            .map(|p| p.offer.id)
            .collect();
        v.sort();
        v
    };
    keep(&st, &from("a", "o1"));
    keep(&st, &from("b", "o2"));
    keep(&st, &from("a", "o3"));
    assert_eq!(ids("a"), ["o1", "o3"]);
    assert_eq!(ids("b"), ["o2"]);
    keep(&st, &from("b", "o3"));
    std::fs::remove_file(st.offer_path("o1")).unwrap();
    st.index.touched("o1");
    assert_eq!((ids("a"), ids("b").len()), (Vec::<String>::new(), 2));
    // (A folder under an offer's name: can't be read, then an offer again.)
    std::fs::create_dir(st.offer_path("o4")).unwrap();
    st.index.touched("o4");
    assert_eq!(ids("a").len(), 0);
    std::fs::remove_dir(st.offer_path("o4")).unwrap();
    keep(&st, &from("a", "o4"));
    assert_eq!(ids("a"), ["o4"]);
    assert_eq!(same_offers(&st), 3);
}

/// Some of what the watch heard lost (its queue overflowed), or the watch ended (the
/// folder removed or moved): the folder is walked whole at the next ask, so bytes
/// written into a kept file in place, which nothing else shows, are counted.
#[test]
fn lost_news_walks_the_folder_whole() {
    let d = idn_common::testing::TempDir::new("idn-sm-files-index-lost");
    let st = State::new(&Config {
        data_dir: d.path().to_owned(),
        files: FileLimits {
            index_watch: Some(false),
            index_rewalk: Duration::from_secs(REWALK_S.hi),
            ..Default::default()
        },
        ..Default::default()
    });
    let dir = st.folder.dir().to_owned();
    std::fs::create_dir_all(&dir).unwrap();
    for i in 0..5 {
        put(&st, &format!("f{i}"), &vec![7u8; 100 + i]);
    }
    let held = same(&st);
    let (_, w, _) = walks(&st);
    append(&dir.join("f1"), 50);
    assert_eq!(st.index.committed(), held, "not seen yet");
    heard(&st, vec![Heard::Name("f3".into()), Heard::Lost]);
    assert_eq!(same(&st), held + 50);
    assert_eq!(walks(&st).1, w + 1, "walked whole");
    append(&dir.join("f2"), 50);
    heard(&st, vec![Heard::Ended]);
    assert_eq!(same(&st), held + 100);
    assert_eq!(walks(&st).1, w + 2, "walked whole");
}

/// With the folder watched (Linux: inotify), names made, removed and renamed by
/// another program, an offer written there, and bytes written into a kept file in place
/// (which no folder time shows) are counted at the next ask, without a listing of the
/// folder; the folder moved away and another made in its place: walked whole and
/// watched again.
#[cfg(target_os = "linux")]
#[test]
fn the_watch_hears_changes_at_once() {
    let d = idn_common::testing::TempDir::new("idn-sm-files-index-watch");
    let st = State::new(&Config {
        data_dir: d.path().to_owned(),
        files: FileLimits {
            index_watch: Some(true),
            // (No full walk on the timer here, however slow the machine.)
            index_rewalk: Duration::from_secs(REWALK_S.hi),
            ..Default::default()
        },
        ..Default::default()
    });
    let dir = st.folder.dir().to_owned();
    std::fs::create_dir_all(&dir).unwrap();
    for i in 0..6 {
        put(&st, &format!("f{i}"), &vec![7u8; 100 + i]);
    }
    same(&st);
    let (lists, w, watched) = walks(&st);
    if !watched && no_watches_left(&dir) {
        return;
    }
    assert!(watched, "the folder is watched");
    std::fs::write(dir.join("stray.bin"), [0u8; 777]).unwrap();
    std::fs::remove_file(dir.join("f2")).unwrap();
    std::fs::rename(dir.join("f3"), dir.join("f9")).unwrap();
    append(&dir.join("f4"), 50);
    let p = an_offer("g1", 10_000);
    std::fs::write(st.offer_path("g1"), serde_json::to_vec(&p).unwrap()).unwrap();
    soon(&st);
    assert_eq!(same_offers(&st), 1);
    assert_eq!(walks(&st), (lists, w, true), "heard, not listed");
    // Moved away, another folder made in its place.
    std::fs::rename(&dir, d.path().join("files-before")).unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("n1"), [1u8; 10]).unwrap();
    soon(&st);
    let (_, w2, watched) = walks(&st);
    assert!(w2 > w, "walked whole");
    assert!(watched, "watched again");
    std::fs::write(dir.join("n2"), [1u8; 20]).unwrap();
    soon(&st);
    assert_eq!(walks(&st).1, w2, "heard, not walked");
}

/// The watch's queue overflowing (one name made and removed until it does) walks the
/// folder whole, and the folder stays watched. Skipped where the system's queue is too
/// long to fill quickly.
#[cfg(target_os = "linux")]
#[test]
fn an_overflow_of_the_watch_walks_the_folder_whole() {
    let Some(max) = std::fs::read_to_string("/proc/sys/fs/inotify/max_queued_events")
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .filter(|m| *m <= 65_536)
    else {
        idn_common::testing::skip("host", "the system's inotify queue is too long to fill");
        return;
    };
    let d = idn_common::testing::TempDir::new("idn-sm-files-index-overflow");
    let st = State::new(&Config {
        data_dir: d.path().to_owned(),
        files: FileLimits {
            index_watch: Some(true),
            index_rewalk: Duration::from_secs(REWALK_S.hi),
            ..Default::default()
        },
        ..Default::default()
    });
    let dir = st.folder.dir().to_owned();
    std::fs::create_dir_all(&dir).unwrap();
    for i in 0..3 {
        put(&st, &format!("f{i}"), &vec![7u8; 100 + i]);
    }
    same(&st);
    let (_, w, watched) = walks(&st);
    if !watched && no_watches_left(&dir) {
        return;
    }
    assert!(watched, "the folder is watched");
    // Three events each (made, closed, removed): half the queue's length in turns fills it.
    let churn = dir.join("churn.tmp");
    for _ in 0..max / 2 + 16 {
        drop(std::fs::File::create(&churn).unwrap());
        std::fs::remove_file(&churn).unwrap();
    }
    // (Read a share of the queue at each ask: the overflow comes at its end.)
    let until = Instant::now() + Duration::from_secs(60);
    while walks(&st).1 == w {
        assert!(Instant::now() < until, "no full walk after the overflow");
        st.index.committed();
    }
    soon(&st);
    assert!(walks(&st).2, "still watched");
}
