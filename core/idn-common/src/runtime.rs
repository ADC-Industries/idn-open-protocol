//! Tokio runtimes a program owns (feature `tokio`): built one way ([`build`]: named
//! threads, a worker count chosen once) and shut down safely wherever they are dropped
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

/// A multi-threaded runtime with every driver, its threads named `name`, `workers` of
/// them (`None`: the machine's cores, at most [`DEFAULT_WORKERS_MOST`]; at least 1).
pub fn build(name: &str, workers: Option<usize>) -> std::io::Result<OwnedRuntime> {
    let n = workers
        .unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map_or(2, |n| n.get())
                .min(DEFAULT_WORKERS_MOST)
        })
        .max(1);
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(n)
        .thread_name(name)
        .enable_all()
        .build()
        .map(OwnedRuntime::new)
}
