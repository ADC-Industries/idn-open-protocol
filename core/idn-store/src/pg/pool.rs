//! The readers the stores of one process share, when they connect to the same database with
//! the same settings.
//!
//! - Each store keeps its own writer, which holds its schema's lock. Its reads take a
//!   connection of the pool for as long as they last, whichever store had it before: every
//!   statement names its schema ([`super::Session`]), and a pooled connection's
//!   `search_path` has no schema of a store in it, so one that didn't would fail and not read
//!   another store's rows.
//! - What belongs to a store goes with it to the connection for that read
//!   ([`Conn::begin_read`]): its log name, its closing, its watch on the server.
//! - The pool has [`Same::most`] connections at the most, and a store one less, so a store
//!   with many long reads always leaves one to the others. Reads that wait are served in the
//!   order they came, those of a store at its most passed over, each for so long at the most
//!   ([`Owner::wait`]).
//! - A thread that is inside a read or a write already never waits here: whoever has the
//!   connections may be waiting for what it holds. When none is free it has one of its own,
//!   beyond the pool's most, closed as its read ends. (Not the connection of the read it is
//!   in: that one's view is from when it began, and would lack what another store has
//!   written since, by this very thread too.)
//! - The connection with the lowest number is used first, and the first one (0) stays open;
//!   the others are closed once unused for a while. The pool ends with its last store.

use super::*;
use std::collections::VecDeque;

/// The pools in use, each held by its stores alone.
static POOLS: Mutex<Vec<Weak<Pool>>> = Mutex::new(Vec::new());

/// What stores must have in common to share their readers: the connection's settings as
/// parsed, and the pool's own. (Never shown: a password is among them.)
struct Same {
    conn: postgres::Config,
    tls: pgtls::Mode,
    ca: Option<std::path::PathBuf>,
    /// The connections the pool has at the most, 2 at least.
    most: usize,
    /// How long one stays open unused.
    idle: Option<Duration>,
}

impl PartialEq for Same {
    fn eq(&self, o: &Same) -> bool {
        let (a, b) = (&self.conn, &o.conn);
        a.get_hosts() == b.get_hosts()
            && a.get_hostaddrs() == b.get_hostaddrs()
            && a.get_ports() == b.get_ports()
            && a.get_dbname() == b.get_dbname()
            && a.get_user() == b.get_user()
            && a.get_password() == b.get_password()
            && a.get_options() == b.get_options()
            && a.get_application_name() == b.get_application_name()
            && a.get_target_session_attrs() == b.get_target_session_attrs()
            && a.get_channel_binding() == b.get_channel_binding()
            && a.get_connect_timeout() == b.get_connect_timeout()
            && a.get_tcp_user_timeout() == b.get_tcp_user_timeout()
            && a.get_keepalives() == b.get_keepalives()
            && a.get_keepalives_idle() == b.get_keepalives_idle()
            && a.get_keepalives_interval() == b.get_keepalives_interval()
            && a.get_keepalives_retries() == b.get_keepalives_retries()
            && self.tls == o.tls
            && self.ca == o.ca
            && self.most == o.most
            && self.idle == o.idle
    }
}

/// What a store brings to a connection it reads on.
pub(super) struct Owner {
    pub(super) id: usize,
    pub(super) cfg: Arc<PgConfig>,
    pub(super) closing: Closing,
    pub(super) reach: Arc<Reach>,
    /// How long a read waits for a connection at the most.
    pub(super) wait: Duration,
}

impl Owner {
    /// Whether a read that waits for a connection since `began` is to go on: not while the
    /// server is away, not past its time, nor past the closing's.
    fn may_wait(&self, began: Instant) -> io::Result<()> {
        if let Some(l) = *self.closing.lock_ok() {
            if Instant::now() >= l.until.min(began.max(l.from) + l.call) {
                return Err(unanswered());
            }
            return Ok(());
        }
        self.reach.begin()?;
        self.reach.wonder(began.elapsed());
        if began.elapsed() < self.wait {
            return Ok(());
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!(
                "database: every connection for reads is busy, for {} s now",
                self.wait.as_secs()
            ),
        ))
    }
}

/// A read waiting for a connection.
struct Waiter {
    ticket: u64,
    store: usize,
    /// For the first connection alone.
    first: bool,
}

#[derive(Default)]
struct State {
    /// The connections made and not in use, by number.
    free: BTreeMap<usize, Arc<Mutex<Seat>>>,
    /// Those in use, with the store that has each.
    out: Vec<(usize, usize)>,
    /// The reads waiting, in the order they came.
    queue: VecDeque<Waiter>,
    ticket: u64,
}

impl State {
    /// The connection `store` may have now, by its number (made already or not); `first`: the
    /// first one alone.
    fn number(&self, store: usize, first: bool, most: usize) -> Option<usize> {
        if self.out.iter().filter(|(_, s)| *s == store).count() + 1 >= most {
            return None;
        }
        (0..if first { 1 } else { most }).find(|n| self.out.iter().all(|(o, _)| o != n))
    }

    /// [`number`](Self::number) for the waiting `ticket`, unless one before it can be served.
    fn turn(&self, ticket: u64, most: usize) -> Option<usize> {
        self.queue
            .iter()
            .find_map(|w| {
                let n = self.number(w.store, w.first, most);
                (w.ticket == ticket || n.is_some()).then_some((w.ticket, n))
            })
            .filter(|(t, _)| *t == ticket)
            .and_then(|(_, n)| n)
    }
}

/// The readers of the stores that connect alike.
pub(super) struct Pool {
    same: Same,
    state: Mutex<State>,
    returned: Condvar,
}

impl Pool {
    /// The pool of `most` connections for `cfg`: the one its like already use, else a new
    /// one. Nothing is connected yet.
    pub(super) fn of(cfg: &PgConfig, most: usize) -> io::Result<Arc<Pool>> {
        let (conn, tls) = connection(cfg)?;
        let same = Same {
            conn,
            tls: tls.mode,
            ca: tls.ca,
            most: most.max(POOL_LEAST),
            idle: reader_idle(cfg),
        };
        let mut pools = POOLS.lock_ok();
        pools.retain(|p| p.strong_count() > 0);
        if let Some(p) = pools
            .iter()
            .filter_map(Weak::upgrade)
            .find(|p| p.same == same)
        {
            return Ok(p);
        }
        let p = Arc::new(Pool {
            same,
            state: Mutex::default(),
            returned: Condvar::new(),
        });
        pools.push(Arc::downgrade(&p));
        Ok(p)
    }

    /// Whether no connection of it was made yet.
    pub(super) fn is_new(&self) -> bool {
        let st = self.state.lock_ok();
        st.free.is_empty() && st.out.is_empty()
    }

    /// A connection for one read of `of`'s, waited for while there is none (`first`: for the
    /// first one alone); with `wait` off one beyond the pool's most then.
    pub(super) fn take(&self, of: &Owner, first: bool, wait: bool) -> io::Result<Lease<'_>> {
        let most = self.same.most;
        let mut st = self.state.lock_ok();
        let n = if wait {
            let ticket = st.ticket;
            st.ticket += 1;
            st.queue.push_back(Waiter {
                ticket,
                store: of.id,
                first,
            });
            let began = Instant::now();
            let got = loop {
                if let Some(n) = st.turn(ticket, most) {
                    break Ok(n);
                }
                if let Err(e) = of.may_wait(began) {
                    break Err(e);
                }
                st = off_runtime(|| self.returned.wait_timeout_ok(st, CLOSING_LOOK).0);
            };
            st.queue.retain(|w| w.ticket != ticket);
            if !st.queue.is_empty() {
                // (The one after it may be served now.)
                self.returned.notify_all();
            }
            Some(got?)
        } else {
            st.number(of.id, first, most)
        };
        let Some(n) = n else {
            drop(st);
            let conn = self.make(of, most)?;
            return Ok(Lease {
                pool: self,
                n: None,
                conn,
                clean: false,
            });
        };
        st.out.push((n, of.id));
        let seat = st.free.remove(&n);
        drop(st);
        let conn = match seat {
            Some(seat) => Conn {
                cfg: of.cfg.clone(),
                writer: false,
                shared: true,
                n,
                idle: self.idle(n),
                seat,
                closing: of.closing.clone(),
                reach: of.reach.clone(),
                silent: Arc::default(),
            },
            None => match self.make(of, n) {
                Ok(c) => c,
                Err(e) => {
                    self.give_back(n, None);
                    if first || !wait {
                        return Err(e);
                    }
                    // (No thread to be had: the first connection is waited for.)
                    return self.take(of, true, wait);
                }
            },
        };
        Ok(Lease {
            pool: self,
            n: Some(n),
            conn,
            clean: true,
        })
    }

    /// How long the connection `n` stays open unused.
    fn idle(&self, n: usize) -> Option<Duration> {
        self.same.idle.filter(|_| n > 0)
    }

    /// The connection `n`, not connected yet.
    fn make(&self, of: &Owner, n: usize) -> io::Result<Conn> {
        let idle = self.idle(n);
        Conn::spawn_for(of.cfg.clone(), false, true, n, idle, &of.closing, &of.reach)
    }

    /// The connection `n` is in use no more; `None`: it is gone, and made anew when it is
    /// needed.
    fn give_back(&self, n: usize, seat: Option<Arc<Mutex<Seat>>>) {
        let mut st = self.state.lock_ok();
        st.out.retain(|(o, _)| *o != n);
        if let Some(seat) = seat {
            st.free.insert(n, seat);
        }
        drop(st);
        self.returned.notify_all();
    }
}

/// A connection while one read has it; back to the pool however the read ends.
pub(super) struct Lease<'a> {
    pool: &'a Pool,
    /// Its number; `None` for one beyond the pool's most, which is closed after.
    pub(super) n: Option<usize>,
    pub(super) conn: Conn,
    /// No transaction is open on it: the next read may have it. (Else it is closed: another
    /// store may not come by for long, and the server would keep the view meanwhile.)
    pub(super) clean: bool,
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        if let Some(n) = self.n {
            // (A thread that didn't answer a closing store may be held by the server still.)
            let keep = self.clean && !self.conn.silent.load(Ordering::SeqCst);
            self.pool.give_back(n, keep.then(|| self.conn.seat.clone()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::reach::tests::Fake;
    use super::*;

    const SHORT: Duration = Duration::from_millis(200);

    fn cfg(url: &str) -> PgConfig {
        PgConfig::new(url, "idn").unwrap()
    }

    fn owner(cfg: &PgConfig, id: usize, wait: Duration) -> Owner {
        let cfg = Arc::new(cfg.clone());
        Owner {
            id,
            cfg: cfg.clone(),
            closing: Closing::default(),
            reach: Reach::new(cfg, None),
            wait,
        }
    }

    fn numbers(p: &Pool) -> (Vec<usize>, usize) {
        let st = p.state.lock_ok();
        (st.free.keys().copied().collect(), st.out.len())
    }

    #[test]
    fn stores_that_connect_alike_share_a_pool() {
        let url = "postgres://u:one@shared.invalid:6000/x";
        let a = Pool::of(&cfg(url), 4).unwrap();
        let same = |c: &PgConfig, most| Arc::ptr_eq(&a, &Pool::of(c, most).unwrap());
        // Another schema, log name or way to write the same thing.
        assert!(same(&cfg(url).with_schema("other").unwrap(), 4));
        assert!(same(
            &cfg(url).log_name(Some("x")).sibling("voice").unwrap(),
            4
        ));
        assert!(same(
            &cfg("host=shared.invalid port=6000 user=u password=one dbname=x"),
            4
        ));
        for other in [
            "postgres://u:two@shared.invalid:6000/x",
            "postgres://v:one@shared.invalid:6000/x",
            "postgres://u:one@other.invalid:6000/x",
            "postgres://u:one@shared.invalid:6001/x",
            "postgres://u:one@shared.invalid:6000/y",
            "postgres://u:one@shared.invalid:6000/x?sslmode=require",
            "postgres://u:one@shared.invalid:6000/x?application_name=z",
        ] {
            assert!(!same(&cfg(other), 4), "{other}");
        }
        assert!(!same(&cfg(url).program("z"), 4));
        assert!(!same(&cfg(url).ca(std::path::Path::new("/ca.pem")), 4));
        assert!(!same(&cfg(url).reader_idle(SHORT), 4));
        assert!(!same(&cfg(url), 5));
        // Gone with the last that uses it.
        let was = Arc::downgrade(&a);
        drop(a);
        assert!(was.upgrade().is_none());
    }

    #[test]
    fn a_store_leaves_one_to_the_others() {
        let s = Fake::start(true);
        let cfg = s.config();
        let p = Pool::of(&cfg, 3).unwrap();
        let (a, b) = (owner(&cfg, 1, SHORT), owner(&cfg, 2, SHORT));
        assert!(p.is_new());
        // One read after the other: the first alone.
        for _ in 0..3 {
            assert_eq!(p.take(&a, false, true).unwrap().n, Some(0));
        }
        assert_eq!(numbers(&p), (vec![0], 0));
        let held = [(); 2].map(|()| p.take(&a, false, true).unwrap());
        // Its third read waits, no longer than it may; the other store's gets the last.
        let began = Instant::now();
        let e = p.take(&a, false, true).err().unwrap();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
        assert!(began.elapsed() >= SHORT);
        assert!(e.to_string().starts_with("database: "));
        let last = p.take(&b, false, true).unwrap();
        assert_eq!((last.n, last.conn.idle), (Some(2), reader_idle(&cfg)));
        assert_eq!(held[0].conn.idle, None, "the first stays open");
        // Inside another read or a write nothing is waited for.
        let extra = p.take(&b, false, false).unwrap();
        assert_eq!(extra.n, None);
        drop(extra);
        drop((held, last));
        assert_eq!(numbers(&p), (vec![0, 1, 2], 0));
        assert!(p.state.lock_ok().queue.is_empty());
    }

    #[test]
    fn reads_are_served_in_the_order_they_came() {
        let mut st = State::default();
        let wait = |st: &mut State, ticket, store, first| {
            st.queue.push_back(Waiter {
                ticket,
                store,
                first,
            });
        };
        // Store 1 has two of three, store 2 the last.
        st.out = vec![(0, 1), (1, 1), (2, 2)];
        wait(&mut st, 1, 1, false);
        wait(&mut st, 2, 2, true);
        wait(&mut st, 3, 3, false);
        wait(&mut st, 4, 2, false);
        let turns = |st: &State| [1, 2, 3, 4].map(|t| st.turn(t, 3));
        assert_eq!(turns(&st), [None; 4]);
        // Store 1 is at its most, and ticket 2 waits for the first alone: ticket 3 it is.
        st.out.pop();
        assert_eq!(turns(&st), [None, None, Some(2), None]);
        // The first one free: store 1 came first.
        st.out = vec![(1, 1), (2, 2)];
        assert_eq!(turns(&st), [Some(0), None, None, None]);
    }

    /// One whose transaction may be open still isn't given to the next read, and its number
    /// is made anew.
    #[test]
    fn a_connection_left_in_a_transaction_is_not_used_again() {
        let s = Fake::start(true);
        let cfg = s.config();
        let p = Pool::of(&cfg, 2).unwrap();
        let a = owner(&cfg, 1, SHORT);
        let mut l = p.take(&a, false, true).unwrap();
        l.clean = false;
        drop(l);
        assert_eq!(numbers(&p), (vec![], 0));
        let l = p.take(&a, false, true).unwrap();
        assert_eq!(l.n, Some(0));
        l.conn.silent.store(true, Ordering::SeqCst);
        drop(l);
        assert_eq!(numbers(&p), (vec![], 0));
    }
}
