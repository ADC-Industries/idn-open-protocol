//! Objects removed with their recordings, and removals the bucket refuses.

use super::*;

/// A hub on `d` whose removals are tried `tries` times.
fn hub_tries(d: &std::path::Path, mem: &Arc<MemoryClips>, tries: u32) -> Arc<Hub> {
    Hub::with_recordings(
        store_in(d),
        d.to_path_buf(),
        Arc::new(NoHost),
        None,
        Recordings::Bucket(ClipsConfig {
            store: mem.clone(),
            place: None,
            settings: ClipSettings {
                delete_tries: tries,
                ..quick()
            },
        }),
        None,
    )
    .unwrap()
}

/// Removing a recording, or the retention forgetting it, removes its object; a removal
/// that failed as the bucket is out of reach is owed until it is back.
#[test]
fn removal_and_retention_remove_the_object() {
    let d = idn_common::testing::TempDir::new("voice-clips-remove");
    let mem = MemoryClips::new();
    // (One try alone: a bucket out of reach counts as none.)
    let hub = hub_tries(&d, &mem, 1);
    let a = record(&hub, None, "ann");
    let b = record(&hub, None, "bob");
    wait_until("both sent", || hub.recordings_status().uploaded == 2);
    assert_eq!(mem.keys().len(), 2);
    // Removed while the bucket can't be reached: the entry goes at once, the object
    // once the bucket is back.
    mem.set_down(true);
    let gone = hub.store.remove_transmission(a).unwrap().unwrap();
    let at = gone.clip().unwrap();
    assert_eq!(hub.store.clip_deletes().unwrap(), std::slice::from_ref(&at));
    let key = at.key.clone();
    hub.clips().unwrap().delete(at);
    assert!(hub.store.transmission(a).unwrap().is_none());
    wait_until("the failure shown", || {
        hub.recordings_status().last_error.is_some()
    });
    assert!(mem.object(&key).is_some());
    mem.set_down(false);
    wait_until("removed once the bucket is back", || {
        mem.object(&key).is_none()
    });
    wait_until("its mark taken off", || {
        hub.store.clip_deletes().unwrap().is_empty()
    });
    assert_eq!(hub.recordings_status().delete_failed, 0);
    // The bucket works again, and the status says so.
    wait_until("the failure over", || {
        hub.recordings_status().last_error.is_none()
    });
    // The retention: the entry and the object.
    hub.prune_before(i64::MAX, crate::store::Numbers::ALL, &|| true)
        .unwrap();
    assert!(hub.store.transmission(b).unwrap().is_none());
    wait_until("the retention's removal", || mem.keys().is_empty());
}

/// A removal the bucket keeps refusing (an object lock) is tried its few times, then
/// the object is left there for good: counted, its mark taken off, the entry gone at
/// once all the same, and uploads go on meanwhile.
#[test]
fn a_refused_removal_is_given_up_after_its_tries() {
    let d = idn_common::testing::TempDir::new("voice-clips-locked");
    let mem = MemoryClips::new();
    let hub = hub_tries(&d, &mem, 3);
    let a = record(&hub, None, "ann");
    wait_until("sent", || hub.recordings_status().uploaded == 1);
    mem.set_locked(true);
    let gone = hub.store.remove_transmission(a).unwrap().unwrap();
    let at = gone.clip().unwrap();
    let key = at.key.clone();
    hub.clips().unwrap().delete(at);
    assert!(
        hub.store.transmission(a).unwrap().is_none(),
        "the entry at once"
    );
    // An upload meanwhile isn't held up by it.
    record(&hub, None, "bob");
    wait_until("given up", || hub.recordings_status().delete_failed == 1);
    wait_until("its mark taken off", || {
        hub.store.clip_deletes().unwrap().is_empty()
    });
    wait_until("the other sent", || hub.recordings_status().uploaded == 2);
    assert!(mem.object(&key).is_some(), "left in the bucket");
    // Not tried again after that.
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(hub.recordings_status().delete_failed, 1);
}

/// A bucket whose key may not list: asked about an object that isn't there, it refuses.
struct NoList(Arc<MemoryClips>);

impl ClipStore for NoList {
    fn put(&self, key: &str, body: Vec<u8>, content_type: &str) -> ClipFuture<'_, ()> {
        self.0.put(key, body, content_type)
    }
    fn get(&self, key: &str) -> ClipFuture<'_, Option<Vec<u8>>> {
        self.0.get(key)
    }
    fn has(&self, key: &str) -> ClipFuture<'_, bool> {
        if self.0.object(key).is_some() {
            return Box::pin(async { Ok(true) });
        }
        Box::pin(async { Err(io::Error::new(io::ErrorKind::PermissionDenied, "403")) })
    }
    fn delete(&self, key: &str) -> ClipFuture<'_, ()> {
        self.0.delete(key)
    }
}

/// A removal with no place noted stays owed when the store in use refuses to say whether
/// the object is there; only the removal itself refused counts as a try.
#[test]
fn a_refused_question_is_no_refused_removal() {
    let d = idn_common::testing::TempDir::new("voice-clips-no-list");
    let mem = MemoryClips::new();
    let start = || {
        Hub::with_recordings(
            store_in(&d),
            d.to_path_buf(),
            Arc::new(NoHost),
            None,
            Recordings::Bucket(ClipsConfig {
                store: Arc::new(NoList(mem.clone())),
                place: Some(place("loc-b", "vit")),
                settings: quick(),
            }),
            None,
        )
        .unwrap()
    };
    let hub = start();
    let id = record(&hub, None, "ann");
    sent(&hub, 1);
    forget_place(&hub, id);
    // (As if it had been put in another bucket.)
    let away = std::mem::take(&mut *mem.objects.lock_ok());
    assert_eq!(away.len(), 1);
    let gone = hub.store.remove_transmission(id).unwrap().unwrap();
    hub.clips().unwrap().delete(gone.clip().unwrap());
    wait_until("owed", || hub.recordings_status().delete_waiting == 1);
    std::thread::sleep(Duration::from_millis(500));
    let s = hub.recordings_status();
    assert_eq!((s.delete_waiting, s.delete_failed), (1, 0));
    assert_eq!(hub.store.clip_deletes().unwrap().len(), 1);
    drop(hub);
    // In the store in use, but locked: that is a removal refused, given up in the end.
    *mem.objects.lock_ok() = away;
    mem.set_locked(true);
    let hub = start();
    wait_until("given up", || hub.recordings_status().delete_failed == 1);
    wait_until("its mark taken off", || {
        hub.store.clip_deletes().unwrap().is_empty()
    });
    assert_eq!(mem.keys().len(), 1);
}
