//! A connection as its callers use it: the jobs sent to its thread and waited for, while the
//! server is there and while the store closes.

use super::*;

/// While a store is closed, the time a call has beside its own for each megabyte it sends.
const CLOSING_PER_MB: Duration = Duration::from_secs(1);

impl Conn {
    pub(super) fn spawn(
        cfg: Arc<PgConfig>,
        writer: bool,
        n: usize,
        closing: &Closing,
        reach: &Arc<Reach>,
    ) -> io::Result<Conn> {
        Conn::spawn_for(cfg, writer, false, n, None, closing, reach)
    }

    /// [`spawn`](Self::spawn) for one whose connection is closed once unused for `idle`, and
    /// made again when it is used; `shared`: one of a [`pool`].
    pub(super) fn spawn_for(
        cfg: Arc<PgConfig>,
        writer: bool,
        shared: bool,
        n: usize,
        idle: Option<Duration>,
        closing: &Closing,
        reach: &Arc<Reach>,
    ) -> io::Result<Conn> {
        let backend = Arc::new(AtomicI32::new(0));
        let mut w = Worker::new(&cfg, writer, closing, reach, backend.clone());
        w.idle = idle;
        w.shared = shared;
        let jobs = w.start(n)?;
        Ok(Conn {
            cfg,
            writer,
            shared,
            n,
            idle,
            seat: Arc::new(Mutex::new(Seat {
                jobs,
                turn: 0,
                backend,
            })),
            closing: closing.clone(),
            reach: reach.clone(),
            silent: Arc::default(),
        })
    }

    /// Begins a read's transaction, the connection being this store's from now on: a [`pool`]'s
    /// may have been another's before.
    pub(super) fn begin_read(&self) -> io::Result<()> {
        let (cfg, closing) = (self.cfg.clone(), self.closing.clone());
        let reach = Arc::downgrade(&self.reach);
        self.call(move |w| {
            w.cfg = cfg;
            w.closing = closing;
            w.reach = reach;
            w.begin(false)
        })
    }

    /// Runs `f` on the connection's thread and waits for it: as long as it takes while the
    /// server is there ([`Reach`]), or while the store closes as long as [`Limits`] say.
    pub(super) fn call<R: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Worker) -> io::Result<R> + Send + 'static,
    ) -> io::Result<R> {
        self.call_sending(0, f)
    }

    /// [`call`](Self::call) for one that sends `bytes` of data: while the store closes it
    /// has longer by [`CLOSING_PER_MB`].
    pub(super) fn call_sending<R: Send + 'static>(
        &self,
        bytes: usize,
        f: impl FnOnce(&mut Worker) -> io::Result<R> + Send + 'static,
    ) -> io::Result<R> {
        let began = Instant::now();
        let limits = || *self.closing.lock_ok();
        let closing = limits();
        if self.silent.load(Ordering::SeqCst) || closing.is_some_and(|l| began >= l.until) {
            return Err(unanswered());
        }
        // While the store closes, each connection asks for itself (nothing comes after it).
        let changes = match self.reach.begin() {
            Ok(n) => n,
            Err(_) if closing.is_some() => self.reach.changes(),
            Err(e) => return Err(e),
        };
        let (tx, rx) = mpsc::sync_channel(1);
        let turn = {
            let seat = self.seat.lock_ok();
            seat.jobs
                .send(Box::new(move |w: &mut Worker| {
                    let _ = tx.send(f(w));
                }))
                .map_err(|_| lost())?;
            seat.turn
        };
        // Most answers are here at once: only a longer wait is told to the runtime.
        match rx.recv_timeout(CLOSING_LOOK) {
            Ok(r) => return r,
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err(lost()),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        let more = CLOSING_PER_MB.mul_f64(bytes as f64 / (1 << 20) as f64);
        off_runtime(|| {
            loop {
                if let Some(l) = limits() {
                    if Instant::now() >= l.until.min(began.max(l.from) + l.call + more) {
                        self.silent.store(true, Ordering::SeqCst);
                        return Err(unanswered());
                    }
                } else if self.reach.changes() != changes {
                    // (Answered just before the server went.)
                    if let Ok(r) = rx.try_recv() {
                        return r;
                    }
                    self.leave(turn);
                    return Err(self.reach.error());
                } else {
                    self.reach.wonder(began.elapsed());
                }
                match rx.recv_timeout(CLOSING_LOOK) {
                    Ok(r) => return r,
                    Err(mpsc::RecvTimeoutError::Disconnected) => return Err(lost()),
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
            }
        })
    }

    /// The thread of `turn` is held by a server that is gone: a new one takes its place, and
    /// the old one ends by itself when its connection does, or when the server answers after
    /// all. A transaction that was open is lost with it.
    fn leave(&self, turn: u64) {
        let mut seat = self.seat.lock_ok();
        if seat.turn != turn {
            return;
        }
        // (The old session may hold the schema's lock still.)
        let backend = Arc::new(AtomicI32::new(seat.backend.load(Ordering::SeqCst)));
        let mut w = Worker::new(
            &self.cfg,
            self.writer,
            &self.closing,
            &self.reach,
            backend.clone(),
        );
        w.idle = self.idle;
        w.shared = self.shared;
        // What is asked of that transaction now, its commit too, fails.
        w.in_tx = true;
        w.failed = true;
        // (No thread to be had: the old one stays, and what is asked of it waits its turn.)
        if let Ok(jobs) = w.start(self.n) {
            *seat = Seat {
                jobs,
                turn: turn + 1,
                backend,
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::SHORT;
    use super::*;
    use crate::reach::tests::{Fake, until};

    /// A database that takes the connection and never answers: a call that waits for it
    /// ends soon after the store is told to close, the next one at once, and none is made
    /// past the closing's end.
    #[test]
    fn a_closing_store_gives_up_on_a_database_that_doesnt_answer() {
        const LONG: Duration = Duration::from_secs(60);
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = silent.local_addr().unwrap().port();
        let url = format!("postgres://u@127.0.0.1:{port}/x");
        let cfg = Arc::new(PgConfig::new(&url, "idn").unwrap());
        let closing = Closing::default();
        let reach = Reach::new(cfg.clone(), None);
        let conn = Conn::spawn(cfg.clone(), true, 0, &closing, &reach).unwrap();
        let waiting = conn.clone();
        let t = std::thread::spawn(move || waiting.call(|w| w.ensure()));
        std::thread::sleep(CLOSING_LOOK * 3);
        assert!(!t.is_finished(), "in use it waits");
        let began = Instant::now();
        *closing.lock_ok() = Some(Limits {
            from: began,
            until: began + LONG,
            call: Duration::from_millis(200),
        });
        let e = t.join().unwrap().unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
        assert!(began.elapsed() >= Duration::from_millis(200));
        assert!(began.elapsed() < LONG / 2, "{:?}", began.elapsed());
        // (Its thread is held still: nothing more is handed to it.)
        assert!(conn.call(|_| Ok(())).is_err());
        // One that answers is asked as ever, until the end.
        let other = Conn::spawn(cfg, false, 0, &closing, &reach).unwrap();
        assert!(other.call(|_| Ok(())).is_ok());
        closing.lock_ok().as_mut().unwrap().until = began;
        assert!(other.call(|_| Ok(())).is_err());
    }

    /// Two connections of a store, a call on each waiting until `held` is dropped.
    struct Waiting {
        reach: Arc<Reach>,
        conns: [Conn; 2],
        calls: [std::thread::JoinHandle<io::Result<u8>>; 2],
        held: Vec<mpsc::Sender<()>>,
    }

    /// [`Waiting`] on `s`, which has `wait` for its answer.
    fn two_waiting(s: &Fake, wait: Duration) -> Waiting {
        let cfg = s.config();
        let closing = Closing::default();
        let reach = Reach::waiting(cfg.clone(), Some(SHORT), wait);
        reach.at(vec![s.place()]);
        let conns =
            [true, false].map(|w| Conn::spawn(cfg.clone(), w, 0, &closing, &reach).unwrap());
        let mut held = Vec::new();
        let calls = conns.clone().map(|c| {
            let (tx, rx) = mpsc::channel::<()>();
            held.push(tx);
            std::thread::spawn(move || {
                c.call(move |w| {
                    w.in_tx = true;
                    let _ = rx.recv();
                    Ok(7)
                })
            })
        });
        Waiting {
            reach,
            conns,
            calls,
            held,
        }
    }

    /// A server that is gone without a word: every call waiting fails with the same error in
    /// a moment, the ones after it at once, and when it answers again the connections work
    /// though their old threads are held still. The transactions that were open can't be
    /// committed any more.
    #[test]
    fn a_server_gone_without_a_word_fails_every_call() {
        let s = Fake::start(false);
        let Waiting {
            reach,
            conns,
            calls,
            held,
        } = two_waiting(&s, SHORT);
        let said: Vec<String> = calls
            .into_iter()
            .map(|t| {
                let e = t.join().unwrap().unwrap_err();
                assert_eq!(e.kind(), io::ErrorKind::ConnectionAborted);
                e.to_string()
            })
            .collect();
        assert_eq!(said[0], said[1]);
        for c in &conns {
            let e = c.call(|_| Ok(())).unwrap_err();
            assert_eq!(e.to_string(), said[0], "the next one");
        }
        s.answers.store(true, Ordering::SeqCst);
        until("back", || reach.away_since_ms().is_none());
        for c in &conns {
            let e = c.call(|w| w.end(true)).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::ConnectionAborted);
            assert_eq!(c.call(|_| Ok(1)).unwrap(), 1);
        }
        drop(held);
    }

    /// A slow statement on a server that answers is waited for.
    #[test]
    fn a_slow_statement_is_not_cut_off() {
        let s = Fake::start(true);
        let Waiting {
            reach, calls, held, ..
        } = two_waiting(&s, Duration::from_secs(10));
        std::thread::sleep(SHORT * 6);
        assert!(calls.iter().all(|t| !t.is_finished()));
        assert_eq!(reach.away_since_ms(), None);
        drop(held);
        for t in calls {
            assert_eq!(t.join().unwrap().unwrap(), 7);
        }
    }

    /// A call that waits on a runtime's worker leaves the runtime's other tasks running.
    #[test]
    fn a_waiting_call_doesnt_hold_the_runtime() {
        let s = Fake::start(true);
        let cfg = s.config();
        let reach = Reach::new(cfg.clone(), None);
        let conn = Conn::spawn(cfg, false, 0, &Closing::default(), &reach).unwrap();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .build()
            .unwrap();
        let (tx, rx) = mpsc::channel::<()>();
        let (began, waits) = mpsc::channel::<()>();
        let call = rt.spawn(async move {
            conn.call(move |_| {
                let _ = began.send(());
                Ok(rx.recv_timeout(Duration::from_secs(20)).is_ok())
            })
        });
        waits.recv().unwrap();
        // The one worker waits for the call, which waits for this task.
        rt.spawn(async move {
            let _ = tx.send(());
        });
        assert!(rt.block_on(call).unwrap().unwrap(), "the other task ran");
    }
}
