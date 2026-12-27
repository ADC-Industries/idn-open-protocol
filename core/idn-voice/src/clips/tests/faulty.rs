//! Buckets that refuse, lose or hold back what they are sent, or panic.

use super::*;

/// A bucket that refuses the recordings of one talker, at every try.
struct Refuses {
    bucket: Arc<MemoryClips>,
    talker: &'static str,
    refused: AtomicU64,
}

impl ClipStore for Refuses {
    fn put(&self, key: &str, body: Vec<u8>, content_type: &str) -> ClipFuture<'_, ()> {
        if key.contains(self.talker) {
            self.refused.fetch_add(1, Ordering::SeqCst);
            return Box::pin(async { Err(io::Error::other("refused")) });
        }
        self.bucket.put(key, body, content_type)
    }
    fn get(&self, key: &str) -> ClipFuture<'_, Option<Vec<u8>>> {
        self.bucket.get(key)
    }
    fn has(&self, key: &str) -> ClipFuture<'_, bool> {
        self.bucket.has(key)
    }
    fn delete(&self, key: &str) -> ClipFuture<'_, ()> {
        self.bucket.delete(key)
    }
}

/// Recordings the bucket always refuses, as many as there are uploads at once, hold up
/// no newer one; they stay on disk, counted as waiting, and are tried again.
#[test]
fn refused_recordings_hold_up_no_others() {
    let d = idn_common::testing::TempDir::new("voice-clips-refused");
    let store = Arc::new(Refuses {
        bucket: MemoryClips::new(),
        talker: "mallory",
        refused: AtomicU64::new(0),
    });
    let hub = Hub::with_recordings(
        store_in(&d),
        d.to_path_buf(),
        Arc::new(NoHost),
        None,
        Recordings::Bucket(ClipsConfig {
            store: store.clone(),
            place: None,
            settings: quick(),
        }),
        None,
    )
    .unwrap();
    assert_eq!(quick().uploads, 2);
    let refused = [record(&hub, None, "mallory"), record(&hub, None, "mallory")];
    wait_until("both refused, more than once", || {
        store.refused.load(Ordering::SeqCst) >= 4
    });
    for n in 1..=3 {
        record(&hub, None, "ann");
        wait_until("a newer one sent", || hub.recordings_status().uploaded == n);
    }
    let before = store.refused.load(Ordering::SeqCst);
    wait_until("the refused ones tried again", || {
        store.refused.load(Ordering::SeqCst) > before
    });
    assert_eq!(hub.recordings_status().waiting, 2);
    assert_eq!(hub.store.clip_uploads().unwrap(), refused);
    for id in refused {
        assert!(crate::record::path(&d, id).exists(), "kept on disk");
    }
}

/// A bucket that says yes to a recording and keeps only its first bytes, or none of it
/// (`keeps`), until `whole`.
struct Loses {
    bucket: Arc<MemoryClips>,
    keeps: Option<usize>,
    whole: AtomicBool,
    puts: AtomicU64,
}

impl ClipStore for Loses {
    fn put(&self, key: &str, mut body: Vec<u8>, content_type: &str) -> ClipFuture<'_, ()> {
        self.puts.fetch_add(1, Ordering::SeqCst);
        if !self.whole.load(Ordering::SeqCst) {
            let Some(n) = self.keeps else {
                return Box::pin(async { Ok(()) });
            };
            body.truncate(n);
        }
        self.bucket.put(key, body, content_type)
    }
    fn get(&self, key: &str) -> ClipFuture<'_, Option<Vec<u8>>> {
        self.bucket.get(key)
    }
    fn has(&self, key: &str) -> ClipFuture<'_, bool> {
        self.bucket.has(key)
    }
    fn size(&self, key: &str) -> ClipFuture<'_, ClipSize> {
        self.bucket.size(key)
    }
    fn delete(&self, key: &str) -> ClipFuture<'_, ()> {
        self.bucket.delete(key)
    }
}

/// A recording's file stays, waiting, until the bucket holds all of it, whatever the
/// bucket said to its sending.
#[test]
fn a_recording_the_bucket_doesnt_hold_keeps_its_file() {
    for keeps in [Some(5), None] {
        let d = idn_common::testing::TempDir::new("voice-clips-lost");
        let store = Arc::new(Loses {
            bucket: MemoryClips::new(),
            keeps,
            whole: AtomicBool::new(false),
            puts: AtomicU64::new(0),
        });
        let hub = Hub::with_recordings(
            store_in(&d),
            d.to_path_buf(),
            Arc::new(NoHost),
            None,
            Recordings::Bucket(ClipsConfig {
                store: store.clone(),
                place: None,
                settings: quick(),
            }),
            None,
        )
        .unwrap();
        let id = record(&hub, None, "ann");
        wait_until("sent more than once", || {
            store.puts.load(Ordering::SeqCst) >= 2
        });
        let s = hub.recordings_status();
        assert_eq!((s.uploaded, s.waiting), (0, 1));
        assert!(crate::record::path(&d, id).exists());
        store.whole.store(true, Ordering::SeqCst);
        wait_until("sent whole", || hub.recordings_status().uploaded == 1);
        assert!(!crate::record::path(&d, id).exists());
        assert_eq!(store.bucket.keys().len(), 1);
    }
}

/// A bucket that remembers what it is sent by its size and gives none of it back, until
/// `whole`; `ranges`: it can be asked for a piece.
struct Hollow {
    bucket: Arc<MemoryClips>,
    ranges: bool,
    whole: AtomicBool,
    puts: AtomicU64,
}

impl ClipStore for Hollow {
    fn put(&self, key: &str, body: Vec<u8>, content_type: &str) -> ClipFuture<'_, ()> {
        self.puts.fetch_add(1, Ordering::SeqCst);
        self.bucket.put(key, body, content_type)
    }
    fn get(&self, key: &str) -> ClipFuture<'_, Option<Vec<u8>>> {
        if self.whole.load(Ordering::SeqCst) {
            return self.bucket.get(key);
        }
        Box::pin(async { Ok(Some(Vec::new())) })
    }
    fn has(&self, key: &str) -> ClipFuture<'_, bool> {
        self.bucket.has(key)
    }
    fn size(&self, key: &str) -> ClipFuture<'_, ClipSize> {
        self.bucket.size(key)
    }
    fn piece(&self, key: &str, start: u64, len: u64) -> ClipFuture<'_, Option<Vec<u8>>> {
        if !self.ranges {
            return Box::pin(async { Ok(None) });
        }
        if self.whole.load(Ordering::SeqCst) {
            return self.bucket.piece(key, start, len);
        }
        Box::pin(async { Ok(Some(Vec::new())) })
    }
    fn delete(&self, key: &str) -> ClipFuture<'_, ()> {
        self.bucket.delete(key)
    }
}

fn hub_hollow(d: &std::path::Path, ranges: bool) -> (Arc<Hub>, Arc<Hollow>) {
    let store = Arc::new(Hollow {
        bucket: MemoryClips::new(),
        ranges,
        whole: AtomicBool::new(false),
        puts: AtomicU64::new(0),
    });
    let hub = Hub::with_recordings(
        store_in(d),
        d.to_path_buf(),
        Arc::new(NoHost),
        None,
        Recordings::Bucket(ClipsConfig {
            store: store.clone(),
            place: None,
            settings: quick(),
        }),
        None,
    )
    .unwrap();
    (hub, store)
}

/// A bucket that has a recording's size and not its content isn't believed: the file
/// stays, waiting, until its last bytes come back as they were sent.
#[test]
fn a_recording_the_bucket_doesnt_give_back_keeps_its_file() {
    let d = idn_common::testing::TempDir::new("voice-clips-hollow");
    let (hub, store) = hub_hollow(&d, true);
    let id = record(&hub, None, "ann");
    wait_until("sent more than once", || {
        store.puts.load(Ordering::SeqCst) >= 2
    });
    let s = hub.recordings_status();
    assert_eq!((s.uploaded, s.waiting), (0, 1));
    assert!(crate::record::path(&d, id).exists());
    store.whole.store(true, Ordering::SeqCst);
    wait_until("sent whole", || hub.recordings_status().uploaded == 1);
    assert!(!crate::record::path(&d, id).exists());
}

/// An object that comes back empty or cut short is an error to whoever reads the
/// recording, not a sound without sound, and is noted once.
#[test]
fn an_object_shorter_than_its_entry_is_an_error() {
    let d = idn_common::testing::TempDir::new("voice-clips-short");
    let (hub, store) = hub_hollow(&d, false);
    let id = record(&hub, None, "ann");
    wait_until("sent", || hub.recordings_status().uploaded == 1);
    let short = || hub.clips().unwrap().sh.short.lock_ok().clone();
    for _ in 0..2 {
        let e = heard(&hub, id).unwrap_err();
        assert!(!not_found(&e), "{e}");
        assert!(e.to_string().contains("gave 0 of"), "{e}");
        assert_eq!(short(), BTreeSet::from([id]));
    }
    store.whole.store(true, Ordering::SeqCst);
    assert_eq!(heard(&hub, id).unwrap(), PACKETS);
    assert!(short().is_empty());
    // Its last byte missing.
    let key = store.bucket.keys().remove(0);
    store
        .bucket
        .objects
        .lock_ok()
        .get_mut(&key)
        .unwrap()
        .0
        .pop();
    let e = heard(&hub, id).unwrap_err();
    assert!(e.to_string().contains("gave"), "{e}");
}

/// A bucket whose code panics for the recordings of `mallory`, and at every removal.
struct Panics(Arc<MemoryClips>);

impl ClipStore for Panics {
    fn put(&self, key: &str, body: Vec<u8>, content_type: &str) -> ClipFuture<'_, ()> {
        assert!(!key.contains("mallory"), "a test's panic");
        self.0.put(key, body, content_type)
    }
    fn get(&self, key: &str) -> ClipFuture<'_, Option<Vec<u8>>> {
        self.0.get(key)
    }
    fn has(&self, key: &str) -> ClipFuture<'_, bool> {
        self.0.has(key)
    }
    fn delete(&self, _: &str) -> ClipFuture<'_, ()> {
        panic!("a test's panic")
    }
}

/// Uploads and removals that panic, more than there are at once, take no place from the
/// next: a newer recording is sent, and what they held stays marked for the next start.
#[test]
fn a_panic_holds_up_no_others() {
    let d = idn_common::testing::TempDir::new("voice-clips-panic");
    let hub = Hub::with_recordings(
        store_in(&d),
        d.to_path_buf(),
        Arc::new(NoHost),
        None,
        Recordings::Bucket(ClipsConfig {
            store: Arc::new(Panics(MemoryClips::new())),
            place: None,
            settings: quick(),
        }),
        None,
    )
    .unwrap();
    assert_eq!(quick().uploads, 2);
    let held: Vec<u64> = (0..3).map(|_| record(&hub, None, "mallory")).collect();
    let sent: Vec<u64> = (0..2).map(|_| record(&hub, None, "ann")).collect();
    wait_until("those after them sent", || {
        hub.recordings_status().uploaded == 2
    });
    assert_eq!(hub.store.clip_uploads().unwrap(), held);
    for id in sent {
        let gone = hub.store.remove_transmission(id).unwrap().unwrap();
        hub.clips().unwrap().delete(gone.clip().unwrap());
    }
    wait_until("both removals owed, with why", || {
        let s = hub.recordings_status();
        s.delete_waiting == 2 && s.last_error.is_some()
    });
    record(&hub, None, "bob");
    wait_until("a newer one sent", || hub.recordings_status().uploaded == 3);
    assert_eq!(hub.store.clip_deletes().unwrap().len(), 2);
}
