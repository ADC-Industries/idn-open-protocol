//! Pictures decoded on the GPU brought down to memory on helper threads, a few at once,
//! paced. One pool for every place that does it: the network decoders and the file
//! player.

use super::*;
use idn_common::sync::LockOk as _;
use std::collections::{BTreeMap, VecDeque};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// GPU pictures downloaded and converted on helper threads, several at once, handed back
/// in the order they went in. Decoding stays on the caller's thread (it is sequential); a
/// 4K picture's download and conversion took about 40 ms, so in series they held 4K H.264
/// to about 20 fps. Downloads at once mostly share the memory path: one took 8 ms alone
/// and 23 ms with two others (+22 % pictures/s), so two by default ([`download_depth`]).
///
/// Each job carries a key (the network decoders' pts, the player's media time), given
/// back with its result, and `J`, the caller's own extra (the player's compressed
/// picture). The helpers' work is the caller's (`T`: the network decoders' [`Decoded`],
/// the player's planar picture); the pool keeps the order, the waiting and the timings.
pub(crate) struct Downloads<J, T> {
    jobs: mpsc::Sender<Job<J>>,
    done: mpsc::Receiver<(u64, io::Result<T>, Timing)>,
    /// On their way, in the order given: sequence number and key.
    in_flight: VecDeque<(u64, i64)>,
    /// Finished, by sequence number, waiting for the ones before them.
    ready: BTreeMap<u64, (io::Result<T>, Timing)>,
    /// The next job's sequence number.
    seq: u64,
    /// Results of jobs numbered below this were given before [`clear`](Self::clear):
    /// dropped when they come.
    cleared: u64,
    /// Helper threads.
    depth: usize,
    /// The helper threads are gone (none left to hand anything back).
    gone: bool,
    /// The timing log's start (`h264 decoder (GPU)`).
    what: String,
    /// Averages over a few seconds, logged.
    sum: Timing,
    decode_s: f64,
    n: u32,
    since: Instant,
    /// The last picture's, for the decoder's measured choice.
    last: Timing,
    /// Called by the helpers after each job ([`wake_by`](Self::wake_by)).
    wake: Arc<std::sync::OnceLock<Wake>>,
}

/// Tells whoever waits for the pictures that one is there.
pub(crate) type Wake = Arc<dyn Fn() + Send + Sync>;

/// One job for a helper: its sequence number, key, the GPU frame and the caller's extra.
type Job<J> = (u64, i64, ffi::Frame, J);

/// A finished job, handed back in order.
pub(crate) struct Done<T> {
    /// The key it was given with.
    pub(crate) key: i64,
    pub(crate) result: io::Result<T>,
    /// The helper's time on it.
    pub(crate) timing: Timing,
}

/// The time between access units, a running average (the frame period a decoder's
/// measured choice compares its work with).
#[derive(Default)]
pub(crate) struct Pace {
    pub(crate) last: Option<Instant>,
    /// Seconds; 0 before the second access unit.
    pub(crate) interval: f64,
    pub(crate) n: u32,
}

impl Pace {
    pub(crate) fn arrived(&mut self) {
        let now = Instant::now();
        if let Some(l) = self.last {
            let d = (now - l).as_secs_f64();
            self.interval = if self.n == 0 {
                d
            } else {
                0.9 * self.interval + 0.1 * d
            };
            self.n += 1;
        }
        self.last = Some(now);
    }
}

/// Seconds spent per picture: download from the GPU, conversion to planes.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub(crate) struct Timing {
    pub(crate) download: f64,
    pub(crate) convert: f64,
}

impl Timing {
    /// Download and conversion together.
    pub(crate) fn total(&self) -> f64 {
        self.download + self.convert
    }
}

/// For programs that decode video, once at start: big picture buffers stay with the
/// allocator between pictures instead of going back to the system and being faulted in
/// and zeroed again for the next (a quarter of a 4K decode's CPU went there). glibc only;
/// not done by the library itself, which also runs inside other programs (OBS).
pub fn keep_frame_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: mallopt only sets the allocator's parameters.
    unsafe {
        libc::mallopt(libc::M_MMAP_THRESHOLD, 32 << 20);
        libc::mallopt(libc::M_TRIM_THRESHOLD, 512 << 20);
    }
}

/// Pictures downloading at once: helper threads, and the most a picture waits behind
/// others before decoding blocks. `IDN_GPU_DOWNLOADS` overrides it (1 = in series).
pub(crate) fn download_depth() -> usize {
    idn_common::switches::value("IDN_GPU_DOWNLOADS")
        .and_then(|v| v.parse().ok())
        .unwrap_or(2usize)
        .clamp(1, 6)
}

/// How often the helpers' timings are logged.
const LOG_EVERY: Duration = Duration::from_secs(10);

impl<J: Send + 'static, T: Send + 'static> Downloads<J, T> {
    /// `depth` helper threads, named `{name}-download-{i}`, each running the work
    /// `helper` makes for it (called once per thread, here: a thread's own scratch frames
    /// and converters). The work takes a GPU frame, its key and the caller's extra, and
    /// gives the result and its timing; the frame is dropped when it returns, so its
    /// surface goes back to the decoder before the result is handed back. `what` starts
    /// the timing log's line.
    pub(crate) fn start<W>(
        name: &str,
        what: String,
        depth: usize,
        mut helper: impl FnMut() -> io::Result<W>,
    ) -> io::Result<Self>
    where
        W: FnMut(ffi::Frame, i64, J) -> (io::Result<T>, Timing) + Send + 'static,
    {
        let depth = depth.max(1);
        let (jobs, rx) = mpsc::channel::<Job<J>>();
        let (tx, done) = mpsc::channel();
        let rx = Arc::new(std::sync::Mutex::new(rx));
        let wake: Arc<std::sync::OnceLock<Wake>> = Arc::default();
        for i in 0..depth {
            let mut work = helper()?;
            let (rx, tx, wake) = (rx.clone(), tx.clone(), wake.clone());
            std::thread::Builder::new()
                .name(format!("{name}-download-{i}"))
                .spawn(move || {
                    let ready = || {
                        if let Some(wake) = wake.get() {
                            wake();
                        }
                    };
                    loop {
                        let job = rx.lock_ok().recv();
                        let Ok((seq, key, frame, extra)) = job else {
                            return;
                        };
                        // A helper going down says so for its job, then ends: the others
                        // stay, so waiting for that job never ended.
                        let w = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            work(frame, key, extra)
                        }));
                        let Ok((r, t)) = w else {
                            let e = io::Error::other("a GPU download thread stopped");
                            let _ = tx.send((seq, Err(e), Timing::default()));
                            ready();
                            return;
                        };
                        if tx.send((seq, r, t)).is_err() {
                            return;
                        }
                        ready();
                    }
                })?;
        }
        Ok(Downloads {
            jobs,
            done,
            in_flight: VecDeque::new(),
            ready: BTreeMap::new(),
            seq: 0,
            cleared: 0,
            depth,
            gone: false,
            what,
            sum: Timing::default(),
            decode_s: 0.0,
            n: 0,
            since: Instant::now(),
            last: Timing::default(),
            wake,
        })
    }

    /// `wake` is called from the helpers' threads as each picture is done (one that waits
    /// for an earlier one too), so that nobody has to look for it. Once; the first stays.
    pub(crate) fn wake_by(&self, wake: Wake) {
        let _ = self.wake.set(wake);
    }

    /// Hands `frame` to the helpers, with its key and the caller's extra.
    pub(crate) fn submit(&mut self, key: i64, frame: ffi::Frame, extra: J) -> io::Result<()> {
        let seq = self.seq;
        self.seq += 1;
        self.jobs
            .send((seq, key, frame, extra))
            .map_err(|_| io::Error::other("download threads gone"))?;
        self.in_flight.push_back((seq, key));
        Ok(())
    }

    /// Helper threads (pictures downloading at once).
    pub(crate) fn depth(&self) -> usize {
        self.depth
    }

    /// Pictures given and not yet handed back (finished ones waiting for an earlier one
    /// included).
    pub(crate) fn len(&self) -> usize {
        self.in_flight.len()
    }

    /// Nothing given that wasn't handed back.
    pub(crate) fn is_empty(&self) -> bool {
        self.in_flight.is_empty()
    }

    /// Pictures still with the helpers (each holds a GPU surface).
    pub(crate) fn working(&self) -> usize {
        self.in_flight.len().saturating_sub(self.ready.len())
    }

    /// The lowest and the highest key not yet handed back.
    pub(crate) fn first_key(&self) -> Option<i64> {
        self.in_flight.iter().map(|&(_, k)| k).min()
    }

    pub(crate) fn last_key(&self) -> Option<i64> {
        self.in_flight.iter().map(|&(_, k)| k).max()
    }

    /// Everything given so far forgotten (a seek): results still to come for it are
    /// dropped when they come.
    pub(crate) fn clear(&mut self) {
        self.cleared = self.seq;
        self.in_flight.clear();
        self.ready.clear();
    }

    /// A result from a helper: counted, and kept unless it was cleared.
    fn take(&mut self, (seq, r, t): (u64, io::Result<T>, Timing)) {
        self.last = t;
        self.sum.download += t.download;
        self.sum.convert += t.convert;
        self.n += 1;
        if seq >= self.cleared {
            self.ready.insert(seq, (r, t));
        }
    }

    /// Takes what the helpers finished; with `wait`, waits that long for one first.
    pub(crate) fn collect(&mut self, wait: Option<Duration>) {
        if let Some(w) = wait.filter(|_| !self.in_flight.is_empty() && !self.gone) {
            match self.done.recv_timeout(w) {
                Ok(d) => self.take(d),
                Err(mpsc::RecvTimeoutError::Disconnected) => self.gone = true,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
        loop {
            match self.done.try_recv() {
                Ok(d) => self.take(d),
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.gone = true;
                    break;
                }
                Err(mpsc::TryRecvError::Empty) => break,
            }
        }
    }

    /// The oldest picture if it is done; with `wait`, waits for it.
    pub(crate) fn next(&mut self, wait: bool) -> Option<Done<T>> {
        self.collect(None);
        let &(oldest, key) = self.in_flight.front()?;
        while wait && !self.gone && !self.ready.contains_key(&oldest) {
            match self.done.recv() {
                Ok(d) => self.take(d),
                Err(_) => self.gone = true,
            }
        }
        if self.gone && !self.ready.contains_key(&oldest) {
            // The helper threads are gone: said, and nothing kept waiting (else the queue
            // stays full, and nothing is handed over again).
            self.in_flight.clear();
            self.ready.clear();
            return Some(Done {
                key,
                result: Err(io::Error::other("the GPU download threads stopped")),
                timing: Timing::default(),
            });
        }
        let (result, timing) = self.ready.remove(&oldest)?;
        self.in_flight.pop_front();
        Some(Done {
            key,
            result,
            timing,
        })
    }

    /// The decoding's own time for a picture (on the caller's thread), for the log.
    pub(crate) fn add_decode(&mut self, secs: f64) {
        self.decode_s += secs;
    }

    /// A picture's share of the helpers' time (they work on several at once): the last
    /// picture's download and conversion over the helpers.
    pub(crate) fn share(&self) -> f64 {
        self.last.total() / self.depth as f64
    }

    /// Every [`LOG_EVERY`], the average decode, download and conversion a picture.
    pub(crate) fn log_timing(&mut self) {
        if self.since.elapsed() < LOG_EVERY || self.n == 0 {
            return;
        }
        let n = self.n as f64;
        idn_open_protocol::log::log(&format!(
            "{}: per picture decode {:.1} ms, download {:.1} ms, convert {:.1} ms \
             ({} downloading at once)",
            self.what,
            self.decode_s * 1e3 / n,
            self.sum.download * 1e3 / n,
            self.sum.convert * 1e3 / n,
            self.depth
        ));
        (self.sum, self.decode_s, self.n) = (Timing::default(), 0.0, 0);
        self.since = Instant::now();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pool whose work sleeps `ms(key)` and gives the key back as its result.
    fn pool(depth: usize, ms: fn(i64) -> u64) -> Downloads<u8, (i64, u8)> {
        Downloads::start("test", "test".into(), depth, move || {
            Ok(move |_f: ffi::Frame, key: i64, extra: u8| {
                std::thread::sleep(Duration::from_millis(ms(key)));
                let t = Timing {
                    download: 0.001,
                    convert: 0.002,
                };
                (Ok((key, extra)), t)
            })
        })
        .unwrap()
    }

    fn frame() -> ffi::Frame {
        ffi::Frame::new().unwrap()
    }

    /// Later pictures finishing first wait for the earlier ones: handed back in the order
    /// given, each with its key and extra.
    #[test]
    fn results_come_back_in_the_order_given() {
        let mut d = pool(3, |k| (6 - k as u64) * 15);
        for k in 0..6 {
            d.submit(k, frame(), k as u8 * 2).unwrap();
        }
        assert_eq!(d.len(), 6);
        assert_eq!((d.first_key(), d.last_key()), (Some(0), Some(5)));
        let mut got = Vec::new();
        while let Some(done) = d.next(true) {
            let (k, x) = done.result.unwrap();
            assert_eq!(k, done.key);
            assert!((done.timing.total() - 0.003).abs() < 1e-12);
            got.push((k, x));
        }
        assert_eq!(got, [(0, 0), (1, 2), (2, 4), (3, 6), (4, 8), (5, 10)]);
        assert!(d.is_empty());
        assert!((d.share() - 0.001).abs() < 1e-12, "{}", d.share());
    }

    /// Without waiting: nothing until the oldest is done, though a later one is.
    #[test]
    fn the_oldest_goes_first_without_waiting() {
        let mut d = pool(2, |k| if k == 0 { 150 } else { 0 });
        d.submit(0, frame(), 0).unwrap();
        d.submit(1, frame(), 0).unwrap();
        d.collect(Some(Duration::from_millis(100)));
        assert!(d.next(false).is_none(), "the first isn't done");
        assert_eq!((d.len(), d.working()), (2, 1));
        assert_eq!(d.next(true).map(|x| x.key), Some(0));
        assert_eq!(d.next(false).map(|x| x.key), Some(1));
        assert!(d.next(false).is_none());
    }

    /// After a clear (a seek) the earlier pictures' results are dropped as they come.
    #[test]
    fn a_clear_drops_what_was_on_its_way() {
        let mut d = pool(2, |k| if k < 10 { 60 } else { 0 });
        for k in 0..3 {
            d.submit(k, frame(), 0).unwrap();
        }
        d.clear();
        assert!(d.is_empty());
        d.submit(99, frame(), 7).unwrap();
        let done = d.next(true).unwrap();
        assert_eq!((done.key, done.result.unwrap()), (99, (99, 7)));
        // The old ones finish later: not handed back.
        std::thread::sleep(Duration::from_millis(200));
        d.collect(None);
        assert!(d.next(false).is_none());
        assert_eq!((d.len(), d.working()), (0, 0));
    }

    /// Helpers that are gone are said, waiting or not, and nothing stays queued behind
    /// them.
    #[test]
    fn helpers_that_are_gone_are_said() {
        for wait in [true, false] {
            let mut d: Downloads<(), ()> = Downloads::start("test-gone", "test".into(), 1, || {
                Ok(
                    |_f: ffi::Frame, _k: i64, _: ()| -> (io::Result<()>, Timing) {
                        panic!("a helper going down (this test)")
                    },
                )
            })
            .unwrap();
            d.submit(5, frame(), ()).unwrap();
            if !wait {
                std::thread::sleep(Duration::from_millis(200));
            }
            let done = d.next(wait).expect("said");
            assert_eq!(done.key, 5);
            assert!(done.result.is_err());
            assert!(d.is_empty());
            assert!(d.next(wait).is_none());
        }
    }

    /// One helper of several going down: its picture is said, the others' come, and
    /// waiting doesn't hang (the others kept the pool open, and the wait
    /// for the lost picture never ended).
    #[test]
    fn one_helper_gone_of_several_is_said() {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut d: Downloads<(), i64> = Downloads::start("test-one", "test".into(), 2, || {
                Ok(
                    |_f: ffi::Frame, k: i64, _: ()| -> (io::Result<i64>, Timing) {
                        if k == 0 {
                            panic!("a helper going down (this test)");
                        }
                        (Ok(k), Timing::default())
                    },
                )
            })
            .unwrap();
            for k in 0..3 {
                d.submit(k, frame(), ()).unwrap();
            }
            let got: Vec<(i64, bool)> = std::iter::from_fn(|| d.next(true))
                .map(|x| (x.key, x.result.is_ok()))
                .collect();
            let _ = tx.send(got);
        });
        let got = rx.recv_timeout(Duration::from_secs(10)).expect("hung");
        assert_eq!(got, [(0, false), (1, true), (2, true)]);
    }

    /// Whoever waits is woken for each picture done, after it can be taken: nobody has to
    /// look for it.
    #[test]
    fn each_picture_done_wakes_who_waits() {
        let mut d = pool(2, |_| 0);
        let (tx, woken) = mpsc::channel();
        d.wake_by(Arc::new(move || {
            let _ = tx.send(());
        }));
        for k in 0..3 {
            d.submit(k, frame(), 0).unwrap();
        }
        for _ in 0..3 {
            woken.recv_timeout(Duration::from_secs(10)).expect("woken");
        }
        let got: Vec<i64> = std::iter::from_fn(|| d.next(false))
            .map(|x| x.key)
            .collect();
        assert_eq!(got, [0, 1, 2]);
    }

    /// The running average of the time between access units.
    #[test]
    fn pace_is_a_running_average() {
        let mut p = Pace::default();
        p.arrived();
        assert_eq!(p.interval, 0.0);
        std::thread::sleep(Duration::from_millis(20));
        p.arrived();
        assert!(p.interval >= 0.019, "{}", p.interval);
        assert_eq!(p.n, 1);
    }
}
