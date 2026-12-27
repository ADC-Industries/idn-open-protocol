//! The readers of a store that shares none.

use super::*;

/// A store's own readers: those made so far that no read has now, made up to `most` as reads
/// come while the others are busy.
pub(super) struct Readers {
    free: Mutex<FreeReaders>,
    returned: Condvar,
    most: usize,
    /// Another one, by its number, not connected yet.
    make: Box<dyn Fn(usize) -> io::Result<Conn> + Send + Sync>,
}

struct FreeReaders {
    conns: Vec<Conn>,
    made: usize,
}

impl Readers {
    /// Those of a store whose first reader is `first` (number 0, connected for good), `most`
    /// of them, each other's connection closed once unused for `idle`.
    pub(super) fn new(first: Conn, most: usize, idle: Option<Duration>) -> Readers {
        let (cfg, closing, reach) = (
            first.cfg.clone(),
            first.closing.clone(),
            first.reach.clone(),
        );
        let make = Box::new(move |n| {
            Conn::spawn_for(cfg.clone(), false, false, n, idle, &closing, &reach)
        });
        Readers {
            free: Mutex::new(FreeReaders {
                conns: vec![first],
                made: 1,
            }),
            returned: Condvar::new(),
            most,
            make,
        }
    }

    /// A reader for one read: the free one with the lowest number, so the ones after it are
    /// left unused when few are needed; one more when none is free and there may be; else
    /// waited for. `first`: the first one alone.
    pub(super) fn take(&self, first: bool) -> Conn {
        let mut free = self.free.lock_ok();
        loop {
            let at = (0..free.conns.len())
                .filter(|i| !first || free.conns[*i].n == 0)
                .min_by_key(|i| free.conns[*i].n);
            if let Some(i) = at {
                return free.conns.swap_remove(i);
            }
            if !first && free.made < self.most {
                // (No thread to be had: one that is out is waited for.)
                if let Ok(c) = (self.make)(free.made) {
                    free.made += 1;
                    return c;
                }
            }
            free = off_runtime(|| self.returned.wait_ok(free));
        }
    }

    pub(super) fn give_back(&self, c: Conn) {
        self.free.lock_ok().conns.push(c);
        // (All of them: one may wait for the first reader alone.)
        self.returned.notify_all();
    }
}

impl Pg {
    /// The one of its own readers for reads inside a write, made at the first of them.
    pub(super) fn for_reads_in_a_write(&self, readers: &Readers) -> io::Result<Conn> {
        if let Some(c) = self.in_write.get() {
            return Ok(c.clone());
        }
        let c = (readers.make)(READERS)?;
        Ok(self.in_write.get_or_init(|| c).clone())
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::SHORT;
    use super::*;
    use crate::reach::tests::Fake;

    /// Readers are made as reads need them at once, up to the most there may be, the one with
    /// the lowest number used first; past that a read waits, and one that waits for the first
    /// alone gets that one.
    #[test]
    fn readers_are_made_as_they_are_needed() {
        let s = Fake::start(true);
        let cfg = s.config();
        let closing = Closing::default();
        let reach = Reach::new(cfg.clone(), None);
        let first = Conn::spawn(cfg, false, 0, &closing, &reach).unwrap();
        let readers = Arc::new(Readers::new(first, 3, Some(SHORT)));
        let made = || readers.free.lock_ok().made;
        for _ in 0..5 {
            let c = readers.take(false);
            assert_eq!((c.n, made()), (0, 1), "one read after the other");
            readers.give_back(c);
        }
        let out: Vec<Conn> = (0..3).map(|_| readers.take(false)).collect();
        assert_eq!(out.iter().map(|c| c.n).collect::<Vec<_>>(), [0, 1, 2]);
        assert_eq!(
            out.iter().map(|c| c.idle).collect::<Vec<_>>(),
            [None, Some(SHORT), Some(SHORT)]
        );
        let waits = |first: bool| {
            let readers = readers.clone();
            std::thread::spawn(move || {
                let c = readers.take(first);
                let n = c.n;
                readers.give_back(c);
                n
            })
        };
        let (any, only) = (waits(false), waits(true));
        std::thread::sleep(SHORT);
        assert!(!any.is_finished() && !only.is_finished());
        assert_eq!(made(), 3);
        let mut out = out.into_iter();
        let first = out.next().unwrap();
        out.for_each(|c| readers.give_back(c));
        assert_ne!(any.join().unwrap(), 0);
        assert!(!only.is_finished());
        readers.give_back(first);
        assert_eq!(only.join().unwrap(), 0);
        assert_eq!(readers.free.lock_ok().conns.len(), 3);
    }
}
