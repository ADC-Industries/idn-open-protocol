//! Recordings sent to a bucket in memory, and what the files of these tests share.

use super::*;
use crate::store::Store;
use crate::{Host, LoginRefused, User};
use std::time::Instant;

mod faulty;
mod places;
mod removals;

struct NoHost;

impl Host for NoHost {
    fn session_user(&self, _: &axum::http::HeaderMap) -> Option<User> {
        None
    }
    fn login(&self, _: &str, _: &str, _: std::net::IpAddr) -> Result<User, LoginRefused> {
        Err(LoginRefused::Wrong)
    }
    fn users(&self) -> Vec<User> {
        Vec::new()
    }
    fn audit(&self, _: &str, _: &str, _: serde_json::Value) {}
}

/// 2026-12-20 14:03:09 UTC.
const START: i64 = 1_797_775_389_000;

/// Three 20 ms CELT packets, mono.
const PACKETS: [&[u8]; 3] = [&[0xF8, 1, 1], &[0xF8, 2, 2], &[0xF8, 3, 3]];

pub(super) fn quick() -> ClipSettings {
    ClipSettings {
        prefix: "voice".into(),
        site: "0123456789ABCDEF".into(),
        retry_first: Duration::from_millis(20),
        retry_max: Duration::from_millis(100),
        timeout: Duration::from_secs(5),
        ..ClipSettings::default()
    }
}

fn transmission(id: u64, channel: Option<u32>, from: &str) -> Transmission {
    Transmission {
        id,
        channel,
        to: Vec::new(),
        from: from.into(),
        start_ms: START,
        end_ms: START + 1000,
        frames: 0,
        handset: None,
        from_id: None,
        object: None,
        object_bytes: None,
        ..Default::default()
    }
}

/// A store in `d`, opened again as soon as the last one has let it go.
fn store_in(d: &std::path::Path) -> Store {
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        match Store::open(d, None) {
            Ok(s) => return s,
            Err(e) if Instant::now() < until => {
                let _ = e;
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => panic!("the store: {e}"),
        }
    }
}

fn hub_on(d: &std::path::Path, mem: &Arc<MemoryClips>) -> Arc<Hub> {
    Hub::with_recordings(
        store_in(d),
        d.to_path_buf(),
        Arc::new(NoHost),
        None,
        Recordings::Bucket(ClipsConfig {
            store: mem.clone(),
            place: None,
            settings: quick(),
        }),
        None,
    )
    .unwrap()
}

/// A talk recorded as the hub's end of a talk does it: its file written, its entry
/// handed to the store to write once the file is.
fn record(hub: &Hub, channel: Option<u32>, from: &str) -> u64 {
    let id = hub.store.next_transmission().unwrap();
    let w = crate::record::Writer::start(&hub.dir).unwrap();
    let t = transmission(id, channel, from);
    let mut r = w.begin(std::slice::from_ref(&t)).unwrap();
    for p in PACKETS {
        r.frame(&Arc::from(p));
    }
    let file = r.finish().pop().unwrap();
    hub.store.put_transmission_when_recorded(move || {
        let frames = file.wait().frames;
        (frames > 0).then_some(Transmission { frames, ..t })
    });
    hub.store.flush().unwrap();
    id
}

fn wait_until(what: &str, f: impl Fn() -> bool) {
    let until = Instant::now() + Duration::from_secs(10);
    while !f() {
        assert!(Instant::now() < until, "{what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn place(location: &str, folder: &str) -> ClipPlace {
    ClipPlace {
        location: location.into(),
        folder: folder.into(),
    }
}

/// Recording `id`'s packets as a replay, an export or a transcript reads them.
fn heard(hub: &Hub, id: u64) -> io::Result<Vec<Vec<u8>>> {
    let t = hub.store.transmission(id)?.unwrap();
    let frames = match hub.sound_of(&t)? {
        crate::hub::Sound::Bucket(at) => hub.bucket_frames(id, &at)?,
        crate::hub::Sound::Disk(f) => f.collect::<io::Result<Vec<_>>>()?,
    };
    Ok(frames.into_iter().map(|f| f.1).collect())
}

/// `id`'s entry as a version that noted no place left it.
fn forget_place(hub: &Hub, id: u64) {
    let t = hub.store.transmission(id).unwrap().unwrap();
    let old = Transmission { place: None, ..t };
    hub.store.put_transmission(&old).unwrap();
    hub.store.flush().unwrap();
}

fn sent(hub: &Hub, n: u64) {
    wait_until("sent", || hub.recordings_status().uploaded == n);
}

#[test]
fn key_parts_are_made_safe() {
    assert_eq!(safe_part("Gate 2/North"), "gate-2-north");
    assert_eq!(safe_part("Équipe_A.b-c"), "-quipe_a.b-c");
    assert_eq!(safe_part(".."), "--");
    assert_eq!(safe_part(""), "-");
    assert_eq!(safe_part(&"x".repeat(100)).len(), 64);
    let t = transmission(42, Some(3), "Ann Smith");
    assert_eq!(
        object_key("Voice//Recs/", "0123456789ABCDEF", &t, Some("Gate 2")),
        "voice/recs/0123456789abcdef/2026-12-20/gate-2/140309-ann-smith-42.opus"
    );
    assert_eq!(
        object_key("", "site", &t, None),
        "site/2026-12-20/direct/140309-ann-smith-42.opus"
    );
    // The talker's stable id, never the name shown, where there is one.
    let t = Transmission {
        from_id: Some("person:AB12".into()),
        ..transmission(43, Some(3), "Ann Smith")
    };
    assert_eq!(
        object_key("", "site", &t, Some("Gate 2")),
        "site/2026-12-20/gate-2/140309-person-ab12-43.opus"
    );
    // A long name is cut so the last part stays 64 characters at most.
    let long = transmission(7, None, &"z".repeat(200));
    let key = object_key("", "s", &long, None);
    let last = key.rsplit('/').next().unwrap();
    assert_eq!(last.len(), 64);
    assert!(last.starts_with("140309-zzz") && last.ends_with("-7.opus"));
}

/// A talk's recording is sent once its entry is written: the object is the Ogg Opus
/// file `/sound` serves, the entry says where, and the file on disk is gone. Read back
/// from the bucket, it is the same packets.
#[test]
fn a_recording_goes_to_the_bucket_and_its_file_goes() {
    let d = idn_common::testing::TempDir::new("voice-clips-up");
    let mem = MemoryClips::new();
    let hub = hub_on(&d, &mem);
    let crew = hub
        .store
        .put_channel(crate::model::Channel {
            id: 0,
            name: "Crew One".into(),
            description: String::new(),
            kind: crate::model::Kind::Walkie {
                half_duplex: false,
                limit_s: 60,
            },
            access: crate::model::Access::Open,
            record: true,
            talk_source: None,
            as_source: false,
            store_forward_s: None,
            jitter_start_ms: None,
            jitter_max_ms: None,
            latency: None,
            talkback: false,
            dispatch_line: false,
            voice: true,
            messaging: true,
        })
        .unwrap();
    let id = record(&hub, Some(crew.id), "ann");
    wait_until("uploaded", || hub.recordings_status().uploaded == 1);
    let keys = mem.keys();
    assert_eq!(
        keys,
        [format!(
            "voice/0123456789abcdef/2026-12-20/crew-one/140309-ann-{id}.opus"
        )]
    );
    let (body, ctype) = mem.object(&keys[0]).unwrap();
    assert_eq!(ctype, CONTENT_TYPE);
    let (expected, _) = crate::ogg::encode(id as u32, 1, PACKETS);
    assert_eq!(body, expected);
    let t = hub.store.transmission(id).unwrap().unwrap();
    assert_eq!(t.object.as_deref(), Some(keys[0].as_str()));
    assert_eq!(t.object_bytes, Some(body.len() as u64));
    assert!(!crate::record::path(&d, id).exists(), "the file is gone");
    assert!(hub.store.clip_uploads().unwrap().is_empty());
    let s = hub.recordings_status();
    assert_eq!((s.store, s.waiting, s.last_error), ("s3", 0, None));
    // An entry read just before it was sent names no object, and its file is gone: the
    // sound is found all the same (played, replayed, exported).
    let before = Transmission {
        object: None,
        object_bytes: None,
        ..t.clone()
    };
    match hub.sound_of(&before).unwrap() {
        crate::hub::Sound::Bucket(at) => assert_eq!(at.key, keys[0]),
        crate::hub::Sound::Disk(_) => panic!("its file is gone"),
    }
    let nowhere = transmission(id + 1000, None, "ann");
    let e = hub.sound_of(&nowhere).err().unwrap();
    assert_eq!(e.kind(), io::ErrorKind::NotFound);
    // Read back from the bucket: the packets, timed 20 ms apart.
    let frames = hub.bucket_frames(id, &t.clip().unwrap()).unwrap();
    let packets: Vec<&[u8]> = frames.iter().map(|f| f.1.as_slice()).collect();
    assert_eq!(packets, PACKETS);
    assert_eq!(frames.iter().map(|f| f.0).collect::<Vec<_>>(), [0, 20, 40]);
}

/// While the bucket can't be reached, a recording waits on disk (counted, the error
/// shown); once it can, the recording is sent.
#[test]
fn a_recording_waits_while_the_bucket_is_down() {
    let d = idn_common::testing::TempDir::new("voice-clips-down");
    let mem = MemoryClips::new();
    mem.set_down(true);
    let hub = hub_on(&d, &mem);
    let id = record(&hub, None, "bob");
    wait_until("the failure shown", || {
        let s = hub.recordings_status();
        s.last_error.is_some() && s.waiting == 1
    });
    assert!(crate::record::path(&d, id).exists(), "kept on disk");
    let file = std::fs::metadata(crate::record::path(&d, id))
        .unwrap()
        .len();
    assert_eq!(hub.recordings_status().waiting_bytes, file);
    assert!(mem.keys().is_empty());
    assert_eq!(hub.store.clip_uploads().unwrap(), [id]);
    mem.set_down(false);
    wait_until("sent once the bucket is back", || {
        hub.recordings_status().uploaded == 1
    });
    let s = hub.recordings_status();
    assert_eq!((s.waiting, s.waiting_bytes, s.last_error), (0, 0, None));
    assert_eq!(mem.keys().len(), 1);
    assert!(mem.keys()[0].contains("/direct/"));
    assert!(!crate::record::path(&d, id).exists());
}

/// A recording's file that isn't there while its folder is empty (a disk of its own not
/// there yet) keeps its mark, and is sent once the file is back.
#[test]
fn a_file_whose_disk_is_away_is_sent_once_it_is_back() {
    let d = idn_common::testing::TempDir::new("voice-clips-disk-away");
    let mem = Arc::new(MemoryClips::default());
    let id = {
        let hub = hub_on(&d, &Arc::new(MemoryClips::default()));
        hub.store.next_transmission().unwrap()
    };
    let file = crate::record::path(d.path(), id);
    let hub = hub_on(&d, &mem);
    hub.store
        .put_transmission_when_recorded(move || Some(transmission(id, Some(1), "ann")));
    idn_common::testing::wait_for("it was tried", Duration::from_secs(10), || {
        hub.status()["recordings"]["last_error"].is_string()
            || !hub.store.clip_uploads().unwrap().is_empty()
    });
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(hub.store.clip_uploads().unwrap(), [id]);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    let mut sound = Vec::new();
    for (n, p) in PACKETS.iter().enumerate() {
        sound.extend((n as u32 * 20).to_le_bytes());
        sound.extend((p.len() as u16).to_le_bytes());
        sound.extend_from_slice(p);
    }
    std::fs::write(&file, sound).unwrap();
    idn_common::testing::wait_for("it is sent", Duration::from_secs(10), || {
        hub.store.clip_uploads().unwrap().is_empty()
    });
    assert!(
        hub.store
            .transmission(id)
            .unwrap()
            .unwrap()
            .object
            .is_some()
    );
}

/// A recording not sent before a stop is sent after the next start.
#[test]
fn a_restart_sends_what_was_left() {
    let d = idn_common::testing::TempDir::new("voice-clips-restart");
    let mem = MemoryClips::new();
    mem.set_down(true);
    let id = {
        let hub = hub_on(&d, &mem);
        let id = record(&hub, None, "ann");
        wait_until("tried", || hub.recordings_status().last_error.is_some());
        id
    };
    assert!(crate::record::path(&d, id).exists());
    mem.set_down(false);
    let hub = hub_on(&d, &mem);
    wait_until("sent after the restart", || {
        hub.recordings_status().uploaded == 1
    });
    assert_eq!(mem.keys().len(), 1);
    assert!(!crate::record::path(&d, id).exists());
    let t = hub.store.transmission(id).unwrap().unwrap();
    assert_eq!(t.object.as_deref(), Some(mem.keys()[0].as_str()));
}

/// With the recordings kept on this machine, nothing is sent and the status says so.
#[test]
fn the_status_names_the_store() {
    let d = idn_common::testing::TempDir::new("voice-clips-none");
    let hub = Hub::new(store_in(&d), d.to_path_buf(), Arc::new(NoHost), None).unwrap();
    assert_eq!(
        hub.recordings_status(),
        ClipStatus {
            store: "database",
            waiting: 0,
            waiting_bytes: 0,
            last_error: None,
            uploaded: 0,
            delete_failed: 0,
            delete_waiting: 0,
        }
    );
    assert!(hub.clips().is_none());
}
