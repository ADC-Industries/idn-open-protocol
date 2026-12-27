//! The store's transactions: each read on a reader, each write on the writer, ended however
//! its closure ended.

use super::*;
use std::cell::RefCell;

thread_local! {
    /// The reads this thread is inside now, by store: a read inside a read uses the same
    /// connection and view, rather than wait for a second reader that every thread
    /// reading at once might be holding.
    static READING: RefCell<Vec<(usize, Conn)>> = const { RefCell::new(Vec::new()) };

    /// The stores this thread is writing in now, by store: a read inside a write never waits
    /// for a reader, which threads waiting for the writer might be holding.
    static WRITING: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
}

/// Ends a transaction however its closure ended (a panic included): rolled back unless
/// it was committed.
struct TxGuard {
    conn: Conn,
    done: bool,
}

impl Drop for TxGuard {
    fn drop(&mut self) {
        if !self.done {
            let _ = self.conn.call(|w| w.end(false));
        }
    }
}

/// Takes the write off [`WRITING`] when it ends.
struct WritingMark(usize);

impl Drop for WritingMark {
    fn drop(&mut self) {
        WRITING.with(|w| {
            let mut w = w.borrow_mut();
            if let Some(i) = w.iter().rposition(|id| *id == self.0) {
                w.remove(i);
            }
        });
    }
}

/// Takes the read off [`READING`] when it ends.
struct ReadingMark(usize);

impl Drop for ReadingMark {
    fn drop(&mut self) {
        READING.with(|r| {
            let mut r = r.borrow_mut();
            if let Some(i) = r.iter().rposition(|(id, _)| *id == self.0) {
                r.remove(i);
            }
        });
    }
}

impl Pg {
    pub(crate) fn read<T>(&self, f: impl FnOnce(&Session) -> io::Result<T>) -> io::Result<T> {
        let inside = READING.with(|r| {
            r.borrow()
                .iter()
                .rev()
                .find(|(id, _)| *id == self.id)
                .map(|(_, c)| c.clone())
        });
        if let Some(conn) = inside {
            return f(&Session::new(conn));
        }
        match &self.readers {
            Source::Own(readers) => self.read_own(readers, f),
            Source::Shared(pool, of) => self.read_shared(pool, of, f),
        }
    }

    /// A read on a connection of the pool.
    fn read_shared<T>(
        &self,
        pool: &pool::Pool,
        of: &pool::Owner,
        f: impl FnOnce(&Session) -> io::Result<T>,
    ) -> io::Result<T> {
        // Whoever has the pool's connections may be waiting for what this thread is in.
        let wait =
            READING.with(|r| r.borrow().is_empty()) && WRITING.with(|w| w.borrow().is_empty());
        let mut lease = pool.take(of, false, wait)?;
        if let Err(e) = lease.conn.begin_read() {
            if !wait || lease.n == Some(0) || self.closing.lock_ok().is_some() {
                return Err(e);
            }
            // (One more connection wasn't to be had, the database at its limit: the one that
            // is always there is waited for.)
            drop(lease);
            lease = pool.take(of, true, wait)?;
            lease.conn.begin_read()?;
        }
        lease.clean = false;
        let (out, ended) = self.on_reader(&lease.conn, f);
        lease.clean = ended;
        out
    }

    /// A read on one of the store's own readers.
    fn read_own<T>(
        &self,
        readers: &Readers,
        f: impl FnOnce(&Session) -> io::Result<T>,
    ) -> io::Result<T> {
        // Back to the pool however the read ends.
        struct Lease<'a>(&'a Readers, Option<Conn>);
        impl Drop for Lease<'_> {
            fn drop(&mut self) {
                if let Some(c) = self.1.take() {
                    self.0.give_back(c);
                }
            }
        }
        let writing = WRITING.with(|w| w.borrow().contains(&self.id));
        let lease = |first: bool| {
            let conn = readers.take(first);
            (conn.clone(), Some(Lease(readers, Some(conn))))
        };
        let (conn, _lease) = if writing {
            // Its own view of what is committed, as a redb read inside a write sees.
            let conn = self.for_reads_in_a_write(readers)?;
            conn.begin_read()?;
            (conn, None)
        } else {
            let (conn, held) = lease(false);
            match conn.begin_read() {
                Ok(()) => (conn, held),
                // (One more connection wasn't to be had, the database at its limit: the
                // reader that is always there is waited for.)
                Err(_) if conn.n > 0 && self.closing.lock_ok().is_none() => {
                    drop(held);
                    let (conn, held) = lease(true);
                    conn.begin_read()?;
                    (conn, held)
                }
                Err(e) => return Err(e),
            }
        };
        self.on_reader(&conn, f).0
    }

    /// Runs `f` in the read begun on `conn` and ends that read; whether it is ended for sure.
    fn on_reader<T>(
        &self,
        conn: &Conn,
        f: impl FnOnce(&Session) -> io::Result<T>,
    ) -> (io::Result<T>, bool) {
        let mut guard = TxGuard {
            conn: conn.clone(),
            done: false,
        };
        READING.with(|r| r.borrow_mut().push((self.id, conn.clone())));
        let mark = ReadingMark(self.id);
        let out = f(&Session::new(conn.clone()));
        drop(mark);
        // A read keeps nothing: it ends the same way whatever `f` returned, and a
        // rollback that fails doesn't take the place of what `f` read.
        guard.done = true;
        let ended = conn.call(|w| w.end(false));
        if let Err(e) = &ended {
            self.cfg.log(&format!("store: ending a read: {e}"));
        }
        (out, ended.is_ok())
    }

    pub(crate) fn write<T>(&self, f: impl FnOnce(&Session) -> io::Result<T>) -> io::Result<T> {
        if self.beside {
            return Err(refused_beside());
        }
        let conn = self.writer();
        conn.call(|w| w.begin(true))?;
        WRITING.with(|w| w.borrow_mut().push(self.id));
        let _mark = WritingMark(self.id);
        let mut guard = TxGuard {
            conn: conn.clone(),
            done: false,
        };
        let out = f(&Session::new(conn.clone()))?;
        guard.done = true;
        conn.call(|w| w.end(true))?;
        Ok(out)
    }
}
