//! A bucket in memory.

use super::*;

/// A bucket in memory, for tests and trials: told to fail ([`MemoryClips::set_down`]),
/// each call fails as a bucket that can't be reached does.
#[derive(Default)]
pub struct MemoryClips {
    /// Each object: its bytes and its content type.
    pub(super) objects: Mutex<BTreeMap<String, (Vec<u8>, String)>>,
    down: AtomicBool,
    /// Removals refused, as a bucket with an object lock refuses them.
    locked: AtomicBool,
}

impl MemoryClips {
    pub fn new() -> Arc<MemoryClips> {
        Arc::new(MemoryClips::default())
    }

    /// Every call fails from now on (`true`), or works again.
    pub fn set_down(&self, down: bool) {
        self.down.store(down, Ordering::SeqCst);
    }

    /// Every removal refused from now on (`true`), as a bucket with an object lock
    /// refuses it, or taken again.
    pub fn set_locked(&self, locked: bool) {
        self.locked.store(locked, Ordering::SeqCst);
    }

    /// The keys there, in order.
    pub fn keys(&self) -> Vec<String> {
        self.objects.lock_ok().keys().cloned().collect()
    }

    /// The object at `key`: its bytes and content type.
    pub fn object(&self, key: &str) -> Option<(Vec<u8>, String)> {
        self.objects.lock_ok().get(key).cloned()
    }

    fn reached(&self) -> io::Result<()> {
        if self.down.load(Ordering::SeqCst) {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionRefused,
                "the bucket can't be reached",
            ));
        }
        Ok(())
    }
}

impl ClipStore for MemoryClips {
    fn put(&self, key: &str, body: Vec<u8>, content_type: &str) -> ClipFuture<'_, ()> {
        let (key, content_type) = (key.to_owned(), content_type.to_owned());
        Box::pin(async move {
            self.reached()?;
            self.objects.lock_ok().insert(key, (body, content_type));
            Ok(())
        })
    }

    fn get(&self, key: &str) -> ClipFuture<'_, Option<Vec<u8>>> {
        let key = key.to_owned();
        Box::pin(async move {
            self.reached()?;
            Ok(self.objects.lock_ok().get(&key).map(|o| o.0.clone()))
        })
    }

    fn has(&self, key: &str) -> ClipFuture<'_, bool> {
        let key = key.to_owned();
        Box::pin(async move {
            self.reached()?;
            Ok(self.objects.lock_ok().contains_key(&key))
        })
    }

    fn size(&self, key: &str) -> ClipFuture<'_, ClipSize> {
        let key = key.to_owned();
        Box::pin(async move {
            self.reached()?;
            let objects = self.objects.lock_ok();
            Ok(objects
                .get(&key)
                .map_or(ClipSize::Missing, |o| ClipSize::Bytes(o.0.len() as u64)))
        })
    }

    fn piece(&self, key: &str, start: u64, len: u64) -> ClipFuture<'_, Option<Vec<u8>>> {
        let key = key.to_owned();
        Box::pin(async move {
            self.reached()?;
            let objects = self.objects.lock_ok();
            let all = objects.get(&key).map_or(&[][..], |o| o.0.as_slice());
            let from = all.len().min(start as usize);
            let to = all.len().min(from.saturating_add(len as usize));
            Ok(Some(all[from..to].to_vec()))
        })
    }

    fn delete(&self, key: &str) -> ClipFuture<'_, ()> {
        let key = key.to_owned();
        Box::pin(async move {
            self.reached()?;
            if self.locked.load(Ordering::SeqCst) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "the object is locked",
                ));
            }
            self.objects.lock_ok().remove(&key);
            Ok(())
        })
    }
}
