//! Tokio runtimes a program owns (feature `tokio`): built one way ([`build`]: named
//! threads, a worker count chosen once; [`Builder`] for any other kind) and shut down safely wherever they are dropped
//! ([`OwnedRuntime`]).

/// A tokio runtime shut down safely wherever it is dropped: waited for (up to
/// [`SHUTDOWN_WAIT`], its ports then free) from a plain thread; let go to end by itself
/// from inside an async context (a host's handle dropped in a task, or the last reference
/// going on another runtime's thread), where tokio panics on waiting ("Cannot drop a
/// runtime in a context where blocking is not allowed").
pub struct OwnedRuntime(Option<tokio::runtime::Runtime>);

/// How long a dropped runtime's tasks are waited for, from a plain thread.
pub const SHUTDOWN_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

/// The most worker threads a runtime gets by default: the services that run one (the
/// Site Manager's link, Voice, the MQTT broker) wait on the network, never compute.
pub const DEFAULT_WORKERS_MOST: usize = 4;

impl OwnedRuntime {
    pub fn new(rt: tokio::runtime::Runtime) -> OwnedRuntime {
        OwnedRuntime(Some(rt))
    }
}

impl std::ops::Deref for OwnedRuntime {
    type Target = tokio::runtime::Runtime;
    fn deref(&self) -> &tokio::runtime::Runtime {
        self.0.as_ref().expect("taken only when dropped")
    }
}

impl Drop for OwnedRuntime {
    fn drop(&mut self) {
        if let Some(rt) = self.0.take() {
            if tokio::runtime::Handle::try_current().is_ok() {
                rt.shutdown_background();
            } else {
                rt.shutdown_timeout(SHUTDOWN_WAIT);
            }
        }
    }
}

/// How a runtime is made: every IDN runtime is built here, always with every driver (the
/// timer, the network) tokio was compiled with.
#[derive(Debug, Clone)]
pub struct Builder {
    /// Worker threads; `None`: it runs on the thread that calls `block_on`.
    workers: Option<usize>,
    name: Option<String>,
    max_blocking: Option<usize>,
}

impl Builder {
    /// `n` worker threads (at least 1).
    pub fn workers(n: usize) -> Builder {
        Builder {
            workers: Some(n.max(1)),
            name: None,
            max_blocking: None,
        }
    }

    /// No threads of its own but those for blocking work: its tasks run on the thread that
    /// calls `block_on`, and only while it does.
    pub fn current_thread() -> Builder {
        Builder {
            workers: None,
            name: None,
            max_blocking: None,
        }
    }

    /// Its threads' name (else tokio's own).
    pub fn name(mut self, name: &str) -> Builder {
        self.name = Some(name.to_owned());
        self
    }

    /// At most `n` threads for blocking work (at least 1; else tokio's own limit).
    pub fn max_blocking(mut self, n: usize) -> Builder {
        self.max_blocking = Some(n.max(1));
        self
    }

    /// The runtime, for one that lives as long as the program or whose end its owner sees
    /// to; [`build_owned`](Self::build_owned) for one that is just dropped.
    pub fn build(&self) -> std::io::Result<tokio::runtime::Runtime> {
        let mut b = match self.workers {
            Some(n) => {
                let mut b = tokio::runtime::Builder::new_multi_thread();
                b.worker_threads(n);
                b
            }
            None => tokio::runtime::Builder::new_current_thread(),
        };
        if let Some(name) = &self.name {
            b.thread_name(name.as_str());
        }
        if let Some(n) = self.max_blocking {
            b.max_blocking_threads(n);
        }
        b.enable_all().build()
    }

    /// [`build`](Self::build), shut down safely wherever it is dropped.
    pub fn build_owned(&self) -> std::io::Result<OwnedRuntime> {
        self.build().map(OwnedRuntime::new)
    }
}

/// A multi-threaded runtime with every driver, its threads named `name`, `workers` of
/// them (`None`: the machine's cores, at most [`DEFAULT_WORKERS_MOST`]; at least 1).
pub fn build(name: &str, workers: Option<usize>) -> std::io::Result<OwnedRuntime> {
    let n = workers.unwrap_or_else(|| {
        std::thread::available_parallelism()
            .map_or(2, |n| n.get())
            .min(DEFAULT_WORKERS_MOST)
    });
    Builder::workers(n).name(name).build_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::runtime::RuntimeFlavor;

    /// The timer and the network work on it (tokio panics where a driver is missing).
    async fn drivers_work() {
        tokio::time::sleep(Duration::from_millis(1)).await;
        tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    }

    fn thread_name() -> Option<String> {
        std::thread::current().name().map(str::to_owned)
    }

    #[test]
    fn workers_as_asked_with_their_name_and_every_driver() {
        let rt = Builder::workers(2).name("idn-rt-test").build().unwrap();
        assert_eq!(rt.handle().runtime_flavor(), RuntimeFlavor::MultiThread);
        assert_eq!(rt.metrics().num_workers(), 2);
        let on = rt.block_on(async {
            drivers_work().await;
            tokio::spawn(async { thread_name() }).await.unwrap()
        });
        assert_eq!(on.as_deref(), Some("idn-rt-test"));
        // At least one, and `build`'s own count.
        let one = Builder::workers(0).build().unwrap();
        assert_eq!(one.metrics().num_workers(), 1);
        let few = build("idn-rt-test", None).unwrap();
        assert!((1..=DEFAULT_WORKERS_MOST).contains(&few.metrics().num_workers()));
        assert_eq!(
            build("idn-rt-test", Some(3))
                .unwrap()
                .metrics()
                .num_workers(),
            3
        );
    }

    #[test]
    fn a_current_thread_runtime_runs_on_its_caller() {
        let rt = Builder::current_thread()
            .name("idn-rt-test")
            .build()
            .unwrap();
        assert_eq!(rt.handle().runtime_flavor(), RuntimeFlavor::CurrentThread);
        let here = std::thread::current().id();
        rt.block_on(async {
            drivers_work().await;
            let task = tokio::spawn(async { std::thread::current().id() });
            assert_eq!(task.await.unwrap(), here);
            // Blocking work on a thread of its own, named.
            let on = tokio::task::spawn_blocking(thread_name).await.unwrap();
            assert_eq!(on.as_deref(), Some("idn-rt-test"));
        });
    }

    /// No more blocking threads than asked: with one, two pieces of work never overlap.
    #[test]
    fn blocking_threads_are_limited() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let rt = Builder::workers(1).max_blocking(1).build().unwrap();
        let (now, most) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let work = || {
            let (now, most) = (now.clone(), most.clone());
            rt.spawn_blocking(move || {
                let n = now.fetch_add(1, Ordering::SeqCst) + 1;
                most.fetch_max(n, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(30));
                now.fetch_sub(1, Ordering::SeqCst);
            })
        };
        let all = [work(), work(), work()];
        rt.block_on(async {
            for w in all {
                w.await.unwrap();
            }
        });
        assert_eq!(most.load(Ordering::SeqCst), 1);
    }
}
