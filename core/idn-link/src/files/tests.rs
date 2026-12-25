use super::*;

#[path = "../../../idn-open-protocol/tests/common/fetch_cases.rs"]
mod fetch_cases;
use fetch_cases::{Case, End, ID, cases};

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("idn-link-files-{name}-{}", new_id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn sha(b: &[u8]) -> String {
    idn_common::hex::hex(ring::digest::digest(&ring::digest::SHA256, b).as_ref())
}

fn pair() -> ((Send, Recv), (Send, Recv)) {
    let (a, b) = tokio::io::duplex(1 << 16);
    let (ar, aw) = tokio::io::split(a);
    let (br, bw) = tokio::io::split(b);
    ((Box::new(aw), Box::new(ar)), (Box::new(bw), Box::new(br)))
}

const LIMITS: Limits<'static> = Limits {
    max_size: 1 << 30,
    pace: None,
};

fn unbounded() -> Budget {
    Budget::new(|| u64::MAX)
}

/// One attempt against a holder serving `path` as `info`, acknowledged (as once kept)
/// when `ack`: the attempt's result (its [`Ack`] said or dropped) and whether the
/// holder saw the file taken whole.
async fn once_with(
    path: &Path,
    info: &FileInfo,
    part: &Path,
    expect: Option<&str>,
    ack: bool,
) -> (io::Result<Option<Fetched>>, bool) {
    let ((fs, fr), (hs, mut hr)) = pair();
    let (p, i) = (path.to_path_buf(), info.clone());
    let holder = tokio::spawn(async move {
        let it = wire::read_item(&mut hr).await.unwrap();
        assert_eq!(it.op, wire::OP_FETCH);
        let lookup =
            move |id: &str| Ok((id == i.id).then(|| (std::fs::File::open(&p).unwrap(), i)));
        serve(hs, hr, &it, lookup, None).await.unwrap_or(false)
    });
    let r = fetch_once(fs, fr, &info.id, part, expect, LIMITS, &unbounded()).await;
    let r = match r {
        Ok(Attempt::Done(f, a)) => {
            if ack {
                a.taken().await;
            } else {
                drop(a);
            }
            Ok(Some(f))
        }
        Ok(Attempt::Again) => Ok(None),
        Err(e) => Err(e),
    };
    (r, holder.await.unwrap())
}

async fn once(
    path: &Path,
    info: &FileInfo,
    part: &Path,
    expect: Option<&str>,
) -> (io::Result<Option<Fetched>>, bool) {
    once_with(path, info, part, expect, true).await
}

fn file(dir: &Path, bytes: &[u8]) -> (PathBuf, FileInfo) {
    let id = new_id();
    let p = dir.join(&id);
    std::fs::write(&p, bytes).unwrap();
    let info = FileInfo {
        id,
        name: "report.pdf".into(),
        size: bytes.len() as u64,
        sha256: sha(bytes),
        from: None,
        time_ms: 0,
    };
    (p, info)
}

#[tokio::test]
async fn a_file_is_fetched_whole_and_the_holder_knows() {
    let d = tmp("whole");
    let bytes: Vec<u8> = (0..700_000u32).map(|i| (i * 7) as u8).collect();
    let (p, info) = file(&d, &bytes);
    let part = d.join("in.part");
    let (r, whole) = once(&p, &info, &part, Some(&info.sha256)).await;
    let Ok(Some(f)) = r else {
        panic!("not fetched")
    };
    assert_eq!(
        (f.size, f.sha256.as_str(), f.name.as_str()),
        (info.size, info.sha256.as_str(), "report.pdf")
    );
    assert_eq!(std::fs::read(&part).unwrap(), bytes);
    assert!(whole, "the holder saw the end acknowledged");
    // The version mark goes only once the file is kept.
    assert!(version_path(&part).exists());
    let folder = Folder::new(d.join("kept"));
    let mut kept = info.clone();
    kept.id = new_id();
    let at = keep(&folder, &part, &kept).unwrap();
    assert_eq!(std::fs::read(at).unwrap(), bytes);
    assert!(!version_path(&part).exists() && !part.exists());
    let _ = std::fs::remove_dir_all(d);
}

#[tokio::test]
async fn not_taken_until_kept_and_a_stop_before_keeping_loses_nothing() {
    let d = tmp("unkept");
    let bytes: Vec<u8> = (0..400_000u32).map(|i| (i % 253) as u8).collect();
    let (p, info) = file(&d, &bytes);
    let part = d.join("in.part");
    // Fetched and checked, but never kept (keeping failed, or a stop): the holder
    // doesn't count it taken, and what was fetched stays, marked with its version.
    let (r, whole) = once_with(&p, &info, &part, Some(&info.sha256), false).await;
    assert!(matches!(r, Ok(Some(_))));
    assert!(!whole, "the holder keeps its copy");
    assert!(part.exists() && version_path(&part).exists());
    // The next fetch resumes at the end, checks it all again, and is acknowledged.
    let (r, whole) = once(&p, &info, &part, Some(&info.sha256)).await;
    assert!(matches!(r, Ok(Some(_))) && whole);
    assert_eq!(std::fs::read(&part).unwrap(), bytes);
    let _ = std::fs::remove_dir_all(d);
}

#[tokio::test]
async fn a_fetch_resumes_from_what_it_holds() {
    let d = tmp("resume");
    let bytes: Vec<u8> = (0..600_000u32).map(|i| (i % 251) as u8).collect();
    let (p, info) = file(&d, &bytes);
    let part = d.join("in.part");
    std::fs::write(&part, &bytes[..250_000]).unwrap();
    std::fs::write(version_path(&part), &info.sha256).unwrap();
    let (r, whole) = once(&p, &info, &part, None).await;
    assert!(matches!(r, Ok(Some(_))));
    assert!(whole);
    assert_eq!(std::fs::read(&part).unwrap(), bytes);
    let _ = std::fs::remove_dir_all(d);
}

#[tokio::test]
async fn a_changed_file_starts_again_at_zero() {
    let d = tmp("changed");
    let bytes = vec![5u8; 300_000];
    let (p, info) = file(&d, &bytes);
    let part = d.join("in.part");
    // Held from an older version of the file.
    std::fs::write(&part, vec![9u8; 1000]).unwrap();
    std::fs::write(version_path(&part), sha(b"older")).unwrap();
    // The holder answers "changed" (§E.12.5's 4) with the new version from 0: what was
    // held is let go and the file comes whole in the same fetch.
    let (r, whole) = once(&p, &info, &part, None).await;
    assert!(matches!(r, Ok(Some(_))) && whole);
    assert_eq!(std::fs::read(&part).unwrap(), bytes);
    let _ = std::fs::remove_dir_all(d);
}

#[tokio::test]
async fn a_part_longer_than_the_file_starts_again() {
    let d = tmp("longer");
    let bytes = vec![3u8; 100_000];
    let (p, info) = file(&d, &bytes);
    let part = d.join("in.part");
    std::fs::write(&part, vec![3u8; 100_001]).unwrap();
    std::fs::write(version_path(&part), &info.sha256).unwrap();
    // Started again from 0 in the same fetch, not an error for ever.
    let (r, whole) = once(&p, &info, &part, None).await;
    assert!(matches!(r, Ok(Some(_))) && whole);
    assert_eq!(std::fs::read(&part).unwrap(), bytes);
    let _ = std::fs::remove_dir_all(d);
}

#[tokio::test]
async fn a_sha_mismatch_is_rejected() {
    let d = tmp("mismatch");
    let (p, mut info) = file(&d, &[1u8; 100_000]);
    info.sha256 = sha(b"something else");
    let part = d.join("in.part");
    let (r, whole) = once(&p, &info, &part, None).await;
    let Err(e) = r else { panic!("refused") };
    assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{e}");
    assert!(!whole && !part.exists());
    let _ = std::fs::remove_dir_all(d);
}

#[tokio::test]
async fn an_unknown_file_and_a_bad_id() {
    let d = tmp("unknown");
    let (p, info) = file(&d, b"abc");
    let mut other = info.clone();
    other.id = "../etc".into();
    let part = d.join("x.part");
    let (r, _) = once(&p, &other, &part, None).await;
    let e = r.err().unwrap();
    assert_eq!(e.kind(), io::ErrorKind::NotFound);
    assert!(is_final_answer(&e), "the holder's answer: {e}");
    let _ = std::fs::remove_dir_all(d);
}

/// A failure here (the part can't be written) is not the holder's answer, whatever
/// its kind: the offer is tried again, not dropped.
#[tokio::test]
async fn a_failure_here_is_not_the_holders_answer() {
    let d = tmp("here");
    let (p, info) = file(&d, &[2u8; 50_000]);
    let part = d.join("in.part");
    std::fs::create_dir_all(&part).unwrap();
    let (r, whole) = once(&p, &info, &part, None).await;
    let Err(e) = r else {
        panic!("a folder written as the part")
    };
    assert!(!is_final_answer(&e), "{e}");
    assert!(!whole);
    let _ = std::fs::remove_dir_all(d);
}

#[tokio::test]
async fn a_fetch_that_does_not_fit_is_refused() {
    let d = tmp("nofit");
    let (p, info) = file(&d, &[1u8; 100_000]);
    let part = d.join("in.part");
    let ((fs, fr), (hs, mut hr)) = pair();
    let (p2, i2) = (p.clone(), info.clone());
    let holder = tokio::spawn(async move {
        let it = wire::read_item(&mut hr).await.unwrap();
        serve(
            hs,
            hr,
            &it,
            move |_| Ok(Some((std::fs::File::open(&p2).unwrap(), i2))),
            None,
        )
        .await
        .unwrap_or(false)
    });
    let small = Budget::new(|| 50_000);
    let r = fetch_once(fs, fr, &info.id, &part, None, LIMITS, &small).await;
    assert_eq!(r.err().unwrap().kind(), io::ErrorKind::StorageFull);
    assert!(!holder.await.unwrap());
    assert_eq!(small.reserved(), 0);
    let _ = std::fs::remove_dir_all(d);
}

#[test]
fn ids_are_one_path_component() {
    assert!(valid_id("0f1e2d3c4b5a69788796a5b4c3d2e1f0"));
    assert!(valid_id("123e4567-e89b-12d3-a456-426614174000"));
    let long = "a".repeat(65);
    for bad in [
        "",
        "..",
        "a/b",
        "a\\b",
        "a.b",
        "x.part",
        long.as_str(),
        "a b",
        "a\0",
    ] {
        assert!(!valid_id(bad), "{bad:?}");
    }
    let f = Folder::new("/srv/files");
    assert!(f.path("../x").is_none() && f.part("a/b").is_none());
    assert_eq!(f.path("abc").unwrap(), PathBuf::from("/srv/files/abc"));
    assert_eq!(
        f.version_part("abc").unwrap(),
        PathBuf::from("/srv/files/abc.v.part")
    );
    assert_eq!(clean_name("C:\\x\\..\\report.pdf"), "report.pdf");
    assert_eq!(clean_name("../"), "file");
    assert_eq!(
        version_path(Path::new("/a/b.part")),
        PathBuf::from("/a/b.v.part")
    );
}

#[test]
fn ranges() {
    assert_eq!(parse_range("bytes=0-99", 1000), Some(Some((0, 99))));
    assert_eq!(parse_range("bytes=900-", 1000), Some(Some((900, 999))));
    assert_eq!(parse_range("bytes=-100", 1000), Some(Some((900, 999))));
    assert_eq!(parse_range("bytes=-5000", 1000), Some(Some((0, 999))));
    assert_eq!(parse_range("bytes=990-2000", 1000), Some(Some((990, 999))));
    assert_eq!(
        parse_range("bytes=0-99999999999999999999999", 1000),
        Some(Some((0, 999)))
    );
    // Valid but not satisfiable: 416.
    assert_eq!(parse_range("bytes=1000-", 1000), None);
    assert_eq!(parse_range("bytes=99999999999999999999999-", 1000), None);
    assert_eq!(parse_range("bytes=-0", 1000), None);
    assert_eq!(parse_range("bytes=0-", 0), None);
    // Not valid: ignored, the whole file sent.
    for bad in [
        "bytes=abc-",
        "bytes=9-3",
        "bytes=-",
        "bytes=5",
        "bytes=+5-9",
        "bytes=-x",
        "bytes=1-2x",
        "bytes=0-1,5-6",
        "items=1-2",
    ] {
        assert_eq!(parse_range(bad, 1000), Some(None), "{bad}");
    }
}

#[tokio::test]
async fn an_invalid_range_gets_the_whole_file() {
    use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
    let d = tmp("range");
    let (p, info) = file(&d, &[7u8; 1000]);
    let get = |r: &'static str| {
        let (p, info) = (p.clone(), info.clone());
        async move {
            let mut h = HeaderMap::new();
            h.insert(header::RANGE, HeaderValue::from_static(r));
            http_file(std::fs::File::open(&p).unwrap(), &info, &h)
                .await
                .status()
        }
    };
    assert_eq!(get("bytes=9-3").await, StatusCode::OK);
    assert_eq!(get("bytes=abc").await, StatusCode::OK);
    assert_eq!(get("bytes=10-19").await, StatusCode::PARTIAL_CONTENT);
    assert_eq!(get("bytes=1000-").await, StatusCode::RANGE_NOT_SATISFIABLE);
    let _ = std::fs::remove_dir_all(d);
}

#[tokio::test]
async fn an_upload_is_hashed_and_bounded() {
    let d = tmp("upload");
    let folder = Folder::new(d.join("files"));
    let chunks: Vec<Result<Vec<u8>, String>> = vec![Ok(vec![1; 1000]), Ok(vec![2; 500])];
    let all = unbounded();
    let info = receive(
        futures::stream::iter(chunks.clone()),
        &folder,
        "up1",
        "a/b.bin",
        10_000,
        &all,
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(info.size, 1500);
    assert_eq!(info.name, "b.bin");
    let mut bytes = vec![1u8; 1000];
    bytes.extend(vec![2u8; 500]);
    assert_eq!(info.sha256, sha(&bytes));
    assert_eq!(folder.get("up1").unwrap(), info);
    let (f, opened) = folder.open("up1").unwrap().unwrap();
    assert_eq!((f.metadata().unwrap().len(), &opened), (1500, &info));
    assert_eq!(folder.list().len(), 1);
    assert!(matches!(
        receive(
            futures::stream::iter(chunks.clone()),
            &folder,
            "up2",
            "x",
            1200,
            &all,
            None,
            None
        )
        .await,
        Err(Refused::TooLarge(1200))
    ));
    assert!(matches!(
        receive(
            futures::stream::iter(chunks.clone()),
            &folder,
            "up2",
            "x",
            1200,
            &all,
            Some(1500),
            None
        )
        .await,
        Err(Refused::TooLarge(1200))
    ));
    // 1000 bytes free less what is in the folder (the kept file's 1500 not counted).
    let fdir = folder.dir().to_path_buf();
    let small = Budget::new(move || (2500 + dir_json(&fdir)).saturating_sub(dir_bytes(&fdir)));
    assert!(matches!(
        receive(
            futures::stream::iter(chunks.clone()),
            &folder,
            "up3",
            "x",
            10_000,
            &small,
            None,
            None
        )
        .await,
        Err(Refused::NoRoom)
    ));
    assert!(matches!(
        receive(
            futures::stream::iter(chunks),
            &folder,
            "up3",
            "x",
            10_000,
            &small,
            Some(1500),
            None
        )
        .await,
        Err(Refused::NoRoom)
    ));
    assert_eq!(
        all.reserved() + small.reserved(),
        0,
        "every reservation given back"
    );
    // Nothing left of the refused ones.
    assert_eq!(folder.list().len(), 1);
    assert!(folder.remove("up1").unwrap());
    assert!(folder.get("up1").is_none() && folder.open("up1").unwrap().is_none());
    let _ = std::fs::remove_dir_all(d);
}

/// Bytes of the descriptions in `dir` (so a test's room can leave them out).
fn dir_json(dir: &Path) -> u64 {
    std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".json"))
        .map(|e| e.metadata().unwrap().len())
        .sum()
}

#[test]
fn two_transfers_at_once_cannot_take_the_same_room() {
    let b = Budget::new(|| 100);
    let mut one = b.hold(60).expect("fits");
    assert_eq!(b.free(), 40);
    assert!(b.hold(60).is_none(), "the room is promised to the first");
    let two = b.hold(40).expect("what is left");
    assert!(b.hold(1).is_none());
    drop(two);
    // As bytes land they are on disk instead (the room callback would count them).
    one.landed(10);
    assert_eq!(b.reserved(), 50);
    assert!(!one.grow(200));
    assert!(one.grow(50));
    drop(one);
    assert_eq!(b.reserved(), 0);
    // A transfer's own view shares the reservations.
    let own = b.with_room(|| 30);
    let _h = b.hold(20).unwrap();
    assert_eq!(own.free(), 10);
}

#[test]
fn a_replaced_file_is_never_paired_with_the_other_description() {
    let d = tmp("replace");
    let folder = Folder::new(d.join("files"));
    let put = |bytes: &[u8]| {
        let t = d.join(format!("{}.up.part", new_id()));
        std::fs::write(&t, bytes).unwrap();
        let info = FileInfo {
            id: "same".into(),
            name: "x".into(),
            size: bytes.len() as u64,
            sha256: sha(bytes),
            from: None,
            time_ms: 0,
        };
        folder.put(&t, &info).unwrap();
        info
    };
    put(&[1u8; 64]);
    let (f, _) = folder.open("same").unwrap().unwrap();
    let b = put(&[2u8; 64]);
    // An open file keeps the bytes it opened; a new open pairs the new ones.
    assert_eq!(f.metadata().unwrap().len(), 64);
    let (f2, i2) = folder.open("same").unwrap().unwrap();
    assert_eq!(i2.sha256, b.sha256);
    let mut got = Vec::new();
    std::io::Read::read_to_end(&mut &f2, &mut got).unwrap();
    assert_eq!(sha(&got), b.sha256);
    let _ = std::fs::remove_dir_all(d);
}

#[tokio::test]
async fn a_low_rate_still_moves_within_the_stall_limit() {
    // Pieces are an eighth of a second's bytes at most, at any rate.
    let p = Pacer::new(1000).unwrap();
    assert_eq!(p.piece(), 125);
    assert_eq!(Pacer::new(1).unwrap().piece(), 1);
    assert_eq!(Pacer::new(1 << 40).unwrap().piece(), CHUNK);
    assert!(Pacer::new(0).is_none());
    // Shared: two senders together keep to the one rate (5 pieces of 1/8 s each).
    let p = Pacer::new(8000).unwrap();
    let t = std::time::Instant::now();
    let (a, b) = (p.clone(), p.clone());
    let one = tokio::spawn(async move {
        for _ in 0..3 {
            a.take(1000).await;
        }
    });
    let two = tokio::spawn(async move {
        for _ in 0..3 {
            b.take(1000).await;
        }
    });
    one.await.unwrap();
    two.await.unwrap();
    let el = t.elapsed();
    assert!(el >= Duration::from_millis(600), "{el:?}");
    assert!(el < Duration::from_secs(5), "{el:?}");
}

/// A put cut short is finished or undone once its new description is old enough to
/// be of no put under way (bytes left with no description were
/// "being put in place" for good).
#[test]
fn a_put_cut_short_is_finished_or_undone() {
    let d = tmp("cut-short");
    let folder = Folder::new(d.clone());
    let info = |id: &str, bytes: &[u8]| FileInfo {
        id: id.into(),
        name: "x".into(),
        size: bytes.len() as u64,
        sha256: sha(bytes),
        from: None,
        time_ms: 0,
    };
    // A new description written long ago (an hour), as a put stopped would leave it.
    let left = |i: &FileInfo| {
        let p = d.join(format!("{}.json.new", i.id));
        std::fs::write(&p, serde_json::to_vec(i).unwrap()).unwrap();
        let f = std::fs::File::options().write(true).open(&p).unwrap();
        f.set_modified(std::time::SystemTime::now() - Duration::from_secs(3600))
            .unwrap();
    };
    // Stopped after the bytes were moved in: finished.
    let b = info("moved", &[7u8; 100]);
    std::fs::write(d.join("moved"), [7u8; 100]).unwrap();
    left(&b);
    let (_, got) = folder.open("moved").unwrap().expect("finished");
    assert_eq!(got, b);
    assert!(!d.join("moved.json.new").exists());
    // Stopped before: the old bytes (their description already gone) and the new
    // description go; the file isn't kept.
    let b = info("not-moved", &[8u8; 100]);
    std::fs::write(d.join("not-moved"), [1u8; 100]).unwrap();
    left(&b);
    assert!(folder.open("not-moved").unwrap().is_none());
    assert!(!d.join("not-moved").exists() && !d.join("not-moved.json.new").exists());
    // Stopped before the old description went: the old file stands.
    let t = d.join("old.up.part");
    std::fs::write(&t, [3u8; 10]).unwrap();
    let old = info("old", &[3u8; 10]);
    folder.put(&t, &old).unwrap();
    left(&info("old", &[4u8; 10]));
    assert_eq!(folder.get("old"), Some(old));
    let ids: Vec<String> = folder.list().into_iter().map(|i| i.id).collect();
    assert_eq!(ids, ["moved", "old"]);
    assert!(!d.join("old.json.new").exists());
    // A new description just written is a put under way: left alone.
    std::fs::write(d.join("young"), [5u8; 10]).unwrap();
    let y = d.join("young.json.new");
    std::fs::write(&y, serde_json::to_vec(&info("young", &[5u8; 10])).unwrap()).unwrap();
    assert!(folder.open("young").is_err());
    assert!(y.exists());
    // A listing mends one too.
    std::fs::write(d.join("listed"), [6u8; 10]).unwrap();
    left(&info("listed", &[6u8; 10]));
    let ids: Vec<String> = folder.list().into_iter().map(|i| i.id).collect();
    assert_eq!(ids, ["listed", "moved", "old"]);
    assert!(!d.join("listed.json.new").exists() && y.exists());
    let _ = std::fs::remove_dir_all(d);
}

#[test]
fn a_file_not_there_is_none_and_a_failure_to_look_is_an_error() {
    let d = tmp("open");
    let folder = Folder::new(d.clone());
    assert!(folder.open("none").unwrap().is_none());
    // Bytes without their description: a put or a remove under way, not "no such file".
    std::fs::write(d.join("bare"), b"abc").unwrap();
    assert!(folder.open("bare").is_err());
    // A description that can't be read (a folder in its place) is an error too.
    std::fs::create_dir_all(d.join("dir.json")).unwrap();
    std::fs::write(d.join("dir"), b"abc").unwrap();
    assert!(folder.open("dir").is_err());
    let _ = std::fs::remove_dir_all(d);
}

#[tokio::test]
async fn a_holder_that_cannot_look_answers_an_error_not_unknown() {
    let d = tmp("lookerr");
    let part = d.join("in.part");
    let ((fs, fr), (hs, mut hr)) = pair();
    let holder = tokio::spawn(async move {
        let it = wire::read_item(&mut hr).await.unwrap();
        serve(
            hs,
            hr,
            &it,
            |_| Err(io::Error::other("too many open files")),
            None,
        )
        .await
        .unwrap_or(false)
    });
    let r = fetch_once(fs, fr, "abc", &part, None, LIMITS, &unbounded()).await;
    let Err(e) = r else { panic!("failed") };
    // Tried again (not NotFound, which drops the file for good).
    assert_eq!(e.kind(), io::ErrorKind::Other, "{e}");
    assert!(!holder.await.unwrap());
    let _ = std::fs::remove_dir_all(d);
}

#[test]
fn a_slow_lookup_leaves_the_runtime_working() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};
    // One worker thread: a lookup that held it would hold every other task too.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let ticked = Arc::new(AtomicBool::new(false));
    let saw = Arc::new(AtomicBool::new(false));
    let d = tmp("slowlook");
    let part = d.join("in.part");
    rt.block_on(async {
        let ((fs, fr), (hs, mut hr)) = pair();
        let (started, on_start) = tokio::sync::oneshot::channel();
        let (t, s) = (ticked.clone(), saw.clone());
        let holder = tokio::spawn(async move {
            let it = wire::read_item(&mut hr).await.unwrap();
            let lookup = move |_: &str| {
                let _ = started.send(());
                // Waits (up to 5 s) for a task spawned once it began.
                let until = Instant::now() + Duration::from_secs(5);
                while !t.load(Ordering::Relaxed) && Instant::now() < until {
                    std::thread::sleep(Duration::from_millis(10));
                }
                s.store(t.load(Ordering::Relaxed), Ordering::Relaxed);
                Err(io::Error::other("looked"))
            };
            serve(hs, hr, &it, lookup, None).await.unwrap_or(false)
        });
        let tick = async {
            let _ = on_start.await;
            let t = ticked.clone();
            let _ = tokio::spawn(async move { t.store(true, Ordering::Relaxed) }).await;
        };
        let free = unbounded();
        let (r, ()) = tokio::join!(fetch_once(fs, fr, "abc", &part, None, LIMITS, &free), tick);
        assert!(r.is_err());
        assert!(!holder.await.unwrap());
    });
    assert!(
        saw.load(Ordering::Relaxed),
        "the runtime stalled behind the lookup"
    );
    let _ = std::fs::remove_dir_all(d);
}

#[test]
fn room_asked_before_the_lock_counts_what_landed_since() {
    // Room seen as 1000 when 40 bytes had landed; 60 more landed since (no longer
    // reserved, not in that answer either): 1000 - 60 - 10 reserved.
    let c = Counts {
        reserved: 10,
        landed: 100,
    };
    assert_eq!(c.free(1000, 40), 930);
    assert_eq!(c.free(50, 40), 0);
    let b = Budget::new(|| 1000);
    let mut h = b.hold(600).unwrap();
    h.landed(600);
    assert_eq!(b.counts.lock_ok().landed, 600);
    assert_eq!(b.reserved(), 0);
    drop(h);
    assert_eq!(b.reserved(), 0);
}

/// One case of the table over the link's streams: what the fetch into `part` came to, and
/// whether the holder saw the file taken.
async fn fetched(c: &Case, part: &Path) -> (io::Result<Option<Fetched>>, bool) {
    if let Some((bytes, version)) = &c.held {
        std::fs::write(part, bytes).unwrap();
        std::fs::write(version_path(part), version).unwrap();
    }
    let ((fs, fr), (mut hs, mut hr)) = pair();
    let (status, body, bytes) = (c.status, c.body.clone(), c.bytes.clone());
    let script = tokio::spawn(async move {
        let it = wire::read_item(&mut hr).await.unwrap();
        // The answer as it is on the wire: the status, the payload's length, the payload.
        let mut answer = vec![status];
        answer.extend((body.len() as u32).to_le_bytes());
        answer.extend(body.as_bytes());
        answer.extend(bytes);
        // (A fetcher that has heard enough lets go of the stream.)
        let _ = hs.write_all(&answer).await;
        let _ = hs.shutdown().await;
        let mut b = [0u8; 1];
        let taken = matches!(hr.read(&mut b).await, Ok(1));
        (
            it.op,
            it.kind,
            String::from_utf8(it.payload).unwrap(),
            taken,
        )
    });
    let r = match fetch_once(fs, fr, ID, part, None, LIMITS, &unbounded()).await {
        Ok(Attempt::Done(f, ack)) => {
            ack.taken().await;
            Ok(Some(f))
        }
        Ok(Attempt::Again) => Ok(None),
        Err(e) => Err(e),
    };
    let (op, kind, ask, taken) = script.await.unwrap();
    assert_eq!((op, kind.as_str()), (15, "idn.file"), "{}", c.what);
    assert_eq!(ask, c.ask, "{}", c.what);
    (r, taken)
}

/// The link's own statuses are the exchange's.
#[test]
fn the_links_statuses_are_the_exchanges() {
    assert_eq!(
        [
            wire::ST_OK,
            wire::ST_ERROR,
            wire::ST_UNKNOWN,
            wire::ST_REFUSED,
            FETCH_CHANGED,
        ],
        [0, 1, 2, 3, 4]
    );
}

/// The table of fetches ([`fetch_cases`]) over the link; the site channel's tests run the
/// same.
#[tokio::test]
async fn the_fetch_table_over_the_link() {
    let d = tmp("table");
    for (i, c) in cases(sha).iter().enumerate() {
        let part = d.join(format!("{i}.part"));
        let (r, taken) = fetched(c, &part).await;
        match (&c.end, r) {
            (End::Whole(bytes), Ok(Some(f))) => {
                assert_eq!(f.size, bytes.len() as u64, "{}", c.what);
                assert_eq!(f.name, "a.bin");
                assert!(std::fs::read(&part).unwrap() == *bytes, "{}", c.what);
                assert!(taken, "{}: the holder hears it", c.what);
            }
            (End::No { kind, last }, Err(e)) => {
                assert_eq!(e.kind(), *kind, "{}: {e}", c.what);
                assert_eq!(is_final_answer(&e), *last, "{}: {e}", c.what);
                assert!(!taken, "{}", c.what);
                if let Some(n) = c.kept {
                    let held = std::fs::metadata(&part).map_or(0, |m| m.len());
                    assert_eq!(held, n as u64, "{}", c.what);
                }
            }
            (_, r) => panic!("{}: {r:?}", c.what),
        }
    }
    let _ = std::fs::remove_dir_all(d);
}

/// What [`serve`] answers `ask` with, byte for byte, of the file at `path` as `info`.
async fn served(path: &Path, info: &FileInfo, ask: &str) -> Vec<u8> {
    let ((mut fs, mut fr), (hs, hr)) = pair();
    // (The fetcher's side ended: nothing taken, no wait for its word.)
    fs.shutdown().await.unwrap();
    let it = Item::new(wire::OP_FETCH, KIND, ask.as_bytes().to_vec());
    let (p, i) = (path.to_path_buf(), info.clone());
    let holder = tokio::spawn(async move {
        let lookup =
            move |id: &str| Ok((id == i.id).then(|| (std::fs::File::open(&p).unwrap(), i)));
        let _ = serve(hs, hr, &it, lookup, None).await;
    });
    let mut all = Vec::new();
    fr.read_to_end(&mut all).await.unwrap();
    holder.await.unwrap();
    all
}

/// The holder's answers as they are on the link, byte for byte: machines of another
/// version read them.
#[tokio::test]
async fn the_holders_answers_on_the_link_byte_for_byte() {
    let d = tmp("bytes");
    let (p, mut info) = file(&d, b"abcdef");
    info.id = ID.into();
    info.name = "a \"b\".pdf".into();
    let v = info.sha256.clone();
    let xml = format!(r#"<idn_file size="6" version="{v}" name="a &quot;b&quot;.pdf"/>"#);
    let answer = |status: u8, rest: &[u8]| {
        let mut a = vec![status];
        a.extend((xml.len() as u32).to_le_bytes());
        a.extend(xml.as_bytes());
        a.extend(rest);
        a
    };
    let other = "0f".repeat(32);
    for (ask, want) in [
        (
            format!(r#"<idn_fetch id="{ID}" offset="0"/>"#),
            answer(0, b"abcdef"),
        ),
        (
            format!(r#"<idn_fetch id="{ID}" offset="4" version="{v}"/>"#),
            answer(0, b"ef"),
        ),
        (
            format!(r#"<idn_fetch id="{ID}" offset="6" version="{v}"/>"#),
            answer(0, b""),
        ),
        (
            format!(r#"<idn_fetch id="{ID}" offset="4" version="{other}"/>"#),
            answer(4, b"abcdef"),
        ),
        (
            format!(r#"<idn_fetch id="{ID}" offset="7" version="{v}"/>"#),
            answer(4, b"abcdef"),
        ),
        (
            r#"<idn_fetch id="another" offset="0"/>"#.to_owned(),
            vec![2, 0, 0, 0, 0],
        ),
        (
            r#"<idn_fetch id="../file-1" offset="0"/>"#.to_owned(),
            vec![2, 0, 0, 0, 0],
        ),
    ] {
        assert_eq!(served(&p, &info, &ask).await, want, "{ask}");
    }
    let bad = served(&p, &info, "<idn_other/>").await;
    let why = Code::BadRequest.why("bad fetch").wire();
    assert_eq!((bad[0], &bad[5..]), (1, why.as_slice()));
    let _ = std::fs::remove_dir_all(d);
}

/// A name with a path in it is only ever its last part here.
#[tokio::test]
async fn a_name_with_a_path_keeps_its_last_part() {
    let d = tmp("names");
    for (i, (sent, kept)) in [
        ("../../etc/passwd", "passwd"),
        ("C:\\x\\y.pdf", "y.pdf"),
        ("..", "file"),
    ]
    .into_iter()
    .enumerate()
    {
        let (p, mut info) = file(&d, b"abc");
        info.name = sent.into();
        let part = d.join(format!("{i}.part"));
        let (r, _) = once(&p, &info, &part, None).await;
        assert_eq!(r.unwrap().unwrap().name, kept, "{sent}");
    }
    let _ = std::fs::remove_dir_all(d);
}
