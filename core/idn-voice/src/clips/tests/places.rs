//! Recordings in several storage locations: read and removed where each was put.

use super::*;

/// Two storage locations a host has, by their ids; a folder in one is the first part of
/// its objects' keys. One taken off the list can't be opened.
#[derive(Clone)]
struct Sites {
    locations: Arc<Mutex<BTreeMap<String, Arc<MemoryClips>>>>,
}

/// A folder of a location of [`Sites`], looked up at each call.
struct Folder(Sites, ClipPlace);

impl Folder {
    fn call<T: Send + 'static>(
        &self,
        key: &str,
        f: impl FnOnce(Arc<MemoryClips>, String) -> ClipFuture<'static, T> + Send + 'static,
    ) -> ClipFuture<'_, T> {
        let there = self.0.locations.lock_ok().get(&self.1.location).cloned();
        let key = format!("{}/{key}", self.1.folder);
        let id = self.1.location.clone();
        Box::pin(async move {
            match there {
                Some(m) => f(m, key).await,
                None => Err(no_location(format!("no storage location {id:?}"))),
            }
        })
    }
}

impl ClipStore for Folder {
    fn put(&self, key: &str, body: Vec<u8>, content_type: &str) -> ClipFuture<'_, ()> {
        let ctype = content_type.to_owned();
        self.call(key, move |m, k| {
            Box::pin(async move { m.put(&k, body, &ctype).await })
        })
    }
    fn get(&self, key: &str) -> ClipFuture<'_, Option<Vec<u8>>> {
        self.call(key, |m, k| Box::pin(async move { m.get(&k).await }))
    }
    fn has(&self, key: &str) -> ClipFuture<'_, bool> {
        self.call(key, |m, k| Box::pin(async move { m.has(&k).await }))
    }
    fn delete(&self, key: &str) -> ClipFuture<'_, ()> {
        self.call(key, |m, k| Box::pin(async move { m.delete(&k).await }))
    }
}

impl Sites {
    fn new() -> (Sites, Arc<MemoryClips>, Arc<MemoryClips>) {
        let (a, b) = (MemoryClips::new(), MemoryClips::new());
        let both = [
            ("loc-a".to_owned(), a.clone()),
            ("loc-b".to_owned(), b.clone()),
        ];
        let locations = Arc::new(Mutex::new(BTreeMap::from(both)));
        (Sites { locations }, a, b)
    }

    fn list(&self, id: &str, there: Option<&Arc<MemoryClips>>) {
        let mut l = self.locations.lock_ok();
        match there {
            Some(m) => l.insert(id.to_owned(), m.clone()),
            None => l.remove(id),
        };
    }

    /// A hub on `d` started with the recordings' store `to` (a location and a folder;
    /// none: this machine).
    fn start(&self, d: &std::path::Path, to: Option<(&str, &str)>) -> Arc<Hub> {
        let recordings = match to {
            None => Recordings::Database,
            Some((location, folder)) => {
                let place = place(location, folder);
                Recordings::Bucket(ClipsConfig {
                    store: Arc::new(Folder(self.clone(), place.clone())),
                    place: Some(place),
                    settings: quick(),
                })
            }
        };
        let me = self.clone();
        let places = ClipPlaces::new(move |p| Arc::new(Folder(me.clone(), p.clone())));
        let (store, host) = (store_in(d), Arc::new(NoHost));
        Hub::with_recordings(store, d.to_path_buf(), host, None, recordings, Some(places)).unwrap()
    }
}

/// Every recording plays from where it was put, whatever the store is now: one in a
/// location, one in another, one kept on this machine; with the store either location,
/// this machine, or another folder. A location taken off the list is said to be.
#[test]
fn a_recording_plays_from_where_it_was_put() {
    let d = idn_common::testing::TempDir::new("voice-clips-places");
    let (sites, a, b) = Sites::new();
    let hub = sites.start(&d, None);
    let here = record(&hub, None, "ann");
    drop(hub);
    let hub = sites.start(&d, Some(("loc-a", "vit")));
    let first = record(&hub, None, "ann");
    sent(&hub, 1);
    drop(hub);
    let hub = sites.start(&d, Some(("loc-b", "vit")));
    let second = record(&hub, None, "bob");
    sent(&hub, 1);
    drop(hub);
    assert_eq!((a.keys().len(), b.keys().len()), (1, 1));
    for to in [
        Some(("loc-b", "vit")),
        None,
        Some(("loc-a", "vit")),
        Some(("loc-a", "other")),
    ] {
        let hub = sites.start(&d, to);
        for id in [here, first, second] {
            assert_eq!(heard(&hub, id).unwrap(), PACKETS, "{id} with {to:?}");
        }
        let t = hub.store.transmission(first).unwrap().unwrap();
        assert_eq!(t.place, Some(place("loc-a", "vit")));
        assert_eq!(hub.store.transmission(here).unwrap().unwrap().place, None);
    }
    let hub = sites.start(&d, None);
    sites.list("loc-a", None);
    let e = heard(&hub, first).unwrap_err();
    assert!(not_found(&e), "{e}");
    assert!(e.to_string().contains("isn't in the list"), "{e}");
    assert_eq!(heard(&hub, second).unwrap(), PACKETS);
    // Out of reach is another thing, and gone is another again.
    b.set_down(true);
    assert!(!not_found(&heard(&hub, second).unwrap_err()));
    b.set_down(false);
    b.objects.lock_ok().clear();
    let e = heard(&hub, second).unwrap_err();
    assert!(not_found(&e) && e.to_string().contains("gone from"), "{e}");
}

/// A removal and the retention take the object out of the place it was put in, with
/// another store in use or none; while that place isn't in the list the removal is
/// owed, over a restart too.
#[test]
fn a_removal_is_made_where_the_recording_was_put() {
    let d = idn_common::testing::TempDir::new("voice-clips-places-remove");
    let (sites, a, b) = Sites::new();
    let hub = sites.start(&d, Some(("loc-a", "vit")));
    let ids = [
        record(&hub, None, "ann"),
        record(&hub, None, "bob"),
        record(&hub, None, "cy"),
    ];
    sent(&hub, 3);
    drop(hub);
    // Another location in use: removed by hand.
    let hub = sites.start(&d, Some(("loc-b", "vit")));
    let gone = hub.store.remove_transmission(ids[0]).unwrap().unwrap();
    hub.clips().unwrap().delete(gone.clip().unwrap());
    wait_until("removed there", || a.keys().len() == 2);
    // Its location off the list: owed, however often it is tried.
    sites.list("loc-a", None);
    let gone = hub.store.remove_transmission(ids[1]).unwrap().unwrap();
    hub.clips().unwrap().delete(gone.clip().unwrap());
    wait_until("owed", || {
        let s = hub.recordings_status();
        s.delete_waiting == 1 && s.last_error.is_some()
    });
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(hub.recordings_status().delete_failed, 0);
    assert_eq!(hub.store.clip_deletes().unwrap().len(), 1);
    drop(hub);
    // None in use now, the location back: what is owed goes, and so does what the
    // retention forgets.
    sites.list("loc-a", Some(&a));
    let hub = sites.start(&d, None);
    wait_until("the owed one removed", || a.keys().len() == 1);
    hub.prune_before(i64::MAX, crate::store::Numbers::ALL, &|| true)
        .unwrap();
    wait_until("the retention's", || a.keys().is_empty());
    wait_until("nothing owed", || {
        hub.store.clip_deletes().unwrap().is_empty() && hub.recordings_status().delete_waiting == 0
    });
    assert!(b.keys().is_empty());
}

/// Recordings of a version that noted no place, in two locations: a start with each
/// notes those it finds there, and all play from then on. One not noted yet says so,
/// and its removal waits for a start with its location.
#[test]
fn places_never_noted_are_noted_once_their_store_is_in_use() {
    let d = idn_common::testing::TempDir::new("voice-clips-unplaced");
    let (sites, a, b) = Sites::new();
    let hub = sites.start(&d, Some(("loc-a", "vit")));
    let (first, removed) = (record(&hub, None, "ann"), record(&hub, None, "ann"));
    sent(&hub, 2);
    drop(hub);
    let hub = sites.start(&d, Some(("loc-b", "vit")));
    let second = record(&hub, None, "bob");
    sent(&hub, 1);
    for id in [first, removed, second] {
        forget_place(&hub, id);
    }
    drop(hub);

    let noted = |hub: &Hub, id: u64| hub.store.transmission(id).unwrap().unwrap().place;
    let hub = sites.start(&d, Some(("loc-b", "vit")));
    wait_until("the second noted", || {
        noted(&hub, second) == Some(place("loc-b", "vit"))
    });
    let e = heard(&hub, first).unwrap_err();
    assert!(
        not_found(&e) && e.to_string().contains("never noted"),
        "{e}"
    );
    assert_eq!(noted(&hub, first), None);
    // Removed: its object isn't here, so the removal is still owed.
    let gone = hub.store.remove_transmission(removed).unwrap().unwrap();
    hub.clips().unwrap().delete(gone.clip().unwrap());
    wait_until("owed", || hub.recordings_status().delete_waiting == 1);
    drop(hub);
    assert_eq!(a.keys().len(), 2);

    let hub = sites.start(&d, Some(("loc-a", "vit")));
    wait_until("the first noted", || {
        noted(&hub, first) == Some(place("loc-a", "vit"))
    });
    wait_until("the owed removal made", || a.keys().len() == 1);
    drop(hub);
    let hub = sites.start(&d, None);
    for id in [first, second] {
        assert_eq!(heard(&hub, id).unwrap(), PACKETS);
    }
    assert_eq!(b.keys().len(), 1);
}

/// The program ended after an unplaced removal's object was removed, before its mark was
/// taken off: the mark says where it was, so the next start ends it, whatever the store.
#[test]
fn a_removal_found_somewhere_ends_after_a_stop() {
    let d = idn_common::testing::TempDir::new("voice-clips-found");
    let (sites, a, _b) = Sites::new();
    let hub = sites.start(&d, Some(("loc-a", "vit")));
    let id = record(&hub, None, "ann");
    sent(&hub, 1);
    forget_place(&hub, id);
    let gone = hub.store.remove_transmission(id).unwrap().unwrap();
    let here = ClipAt {
        place: Some(place("loc-a", "vit")),
        ..gone.clip().unwrap()
    };
    // (As the removal does it, up to the stop.)
    hub.store.clip_delete_in(&here).unwrap();
    a.objects.lock_ok().clear();
    assert_eq!(hub.store.clip_deletes().unwrap(), [here]);
    drop(hub);
    let hub = sites.start(&d, Some(("loc-b", "vit")));
    wait_until("nothing owed", || {
        hub.store.clip_deletes().unwrap().is_empty() && hub.recordings_status().delete_waiting == 0
    });
    assert_eq!(hub.recordings_status().delete_failed, 0);
}

/// The object an upload left, its end not noted before a stop, is removed once the
/// recording went elsewhere, or was removed before it was sent again.
#[test]
fn an_upload_cut_off_leaves_no_object_behind() {
    let d = idn_common::testing::TempDir::new("voice-clips-cut-off");
    let (sites, a, b) = Sites::new();
    a.set_down(true);
    // A recording tried in the first location, and its object there after all.
    let tried = |hub: &Hub| {
        let id = record(hub, None, "ann");
        wait_until("tried", || hub.recordings_status().last_error.is_some());
        let t = transmission(id, None, "ann");
        let key = object_key(&quick().prefix, &quick().site, &t, None);
        let object = (b"sound".to_vec(), CONTENT_TYPE.to_owned());
        a.objects.lock_ok().insert(format!("vit/{key}"), object);
        id
    };
    let hub = sites.start(&d, Some(("loc-a", "vit")));
    tried(&hub);
    drop(hub);
    a.set_down(false);
    let hub = sites.start(&d, Some(("loc-b", "vit")));
    sent(&hub, 1);
    wait_until("the first one removed", || a.keys().is_empty());
    assert_eq!(b.keys().len(), 1);
    drop(hub);
    // Removed before it was sent again.
    a.set_down(true);
    let hub = sites.start(&d, Some(("loc-a", "vit")));
    let id = tried(&hub);
    hub.store.remove_transmission(id).unwrap().unwrap();
    assert_eq!(hub.store.clip_deletes().unwrap().len(), 1);
    a.set_down(false);
    wait_until("its object removed", || a.keys().is_empty());
    wait_until("nothing owed", || {
        hub.store.clip_deletes().unwrap().is_empty()
    });
    assert_eq!(b.keys().len(), 1);
}

/// One read before the look at the start came to it has its place noted by the read.
#[test]
fn a_read_notes_the_place() {
    let d = idn_common::testing::TempDir::new("voice-clips-read-notes");
    let (sites, _a, _b) = Sites::new();
    let hub = sites.start(&d, Some(("loc-a", "vit")));
    let id = record(&hub, None, "ann");
    sent(&hub, 1);
    // (The start's look is over by then: there was nothing to look for.)
    forget_place(&hub, id);
    assert_eq!(heard(&hub, id).unwrap(), PACKETS);
    wait_until("noted", || {
        let t = hub.store.transmission(id).unwrap().unwrap();
        t.place == Some(place("loc-a", "vit"))
    });
}
