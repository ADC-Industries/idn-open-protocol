//! Blocking work off the runtime's threads, each piece on a thread of its own. The system
//! may refuse a new thread (a container at its task limit): tokio's `spawn_blocking` and its
//! name lookups panic then; here it is logged and is the caller's error.

use idn_common::backoff::Backoff;
use idn_common::log::Troubles;
use idn_common::sync::LockOk as _;
use std::io;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs as _};
use std::sync::{Arc, Mutex};
use std::time::Duration;

type Job = Box<dyn FnOnce() + Send>;

/// What a thread was refused for: each said once until one starts for it again.
static REFUSED: Troubles = Troubles::new();

/// The system's way to start `job`, on a thread of its own, not waited for.
fn thread(job: Job) -> io::Result<()> {
    std::thread::Builder::new()
        .name("idn-link-work".into())
        .spawn(job)
        .map(drop)
}

/// Starts `job` on a thread of its own. An error (the system's, logged here with `what`
/// it was for): it didn't run.
pub(crate) fn start(what: &str, job: impl FnOnce() + Send + 'static) -> io::Result<()> {
    start_on(&thread, what, Box::new(job))
}

fn start_on(spawn: &impl Fn(Job) -> io::Result<()>, what: &str, job: Job) -> io::Result<()> {
    let r = spawn(job);
    match &r {
        Ok(()) => {
            REFUSED.over(what);
        }
        Err(e) => {
            if REFUSED.is_new(what, &e.to_string()) {
                idn_open_protocol::log::log(&format!(
                    "link: {what}: not started, the system refused a thread: {e}"
                ));
            }
        }
    }
    r
}

/// `f`'s result, run off the runtime's threads (with the runtime entered, as tokio's
/// blocking threads have it). An error: no thread for it (`f` didn't run), or `f` panicked.
pub(crate) async fn run<T: Send + 'static>(
    what: &str,
    f: impl FnOnce() -> T + Send + 'static,
) -> io::Result<T> {
    run_on(&thread, what, f).await
}

async fn run_on<T: Send + 'static>(
    spawn: &impl Fn(Job) -> io::Result<()>,
    what: &str,
    f: impl FnOnce() -> T + Send + 'static,
) -> io::Result<T> {
    let rt = tokio::runtime::Handle::current();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let job = Box::new(move || {
        let _rt = rt.enter();
        let _ = tx.send(f());
    });
    start_on(spawn, what, job)?;
    rx.await
        .map_err(|_| io::Error::other(format!("{what}: ended without a result")))
}

/// Runs `f` on a thread of its own, not waited for. Refused one, it is tried again (after
/// 1 s, doubling to 30 s) until it starts or `give_up` says so.
pub(crate) fn detached(
    what: &'static str,
    give_up: impl Fn() -> bool + Send + 'static,
    f: impl FnOnce() + Send + 'static,
) {
    let rt = crate::machine::client::runtime().handle();
    detached_on(thread, rt, what, give_up, f);
}

fn detached_on(
    spawn: impl Fn(Job) -> io::Result<()> + Send + 'static,
    rt: &tokio::runtime::Handle,
    what: &'static str,
    give_up: impl Fn() -> bool + Send + 'static,
    f: impl FnOnce() + Send + 'static,
) {
    // (Kept outside the job: a refused thread's job is dropped.)
    let f = Arc::new(Mutex::new(Some(f)));
    let attempt = move || {
        let f = f.clone();
        let job = Box::new(move || {
            let f = f.lock_ok().take();
            if let Some(f) = f {
                f();
            }
        });
        start_on(&spawn, what, job).is_ok()
    };
    if attempt() {
        return;
    }
    rt.spawn(async move {
        let mut backoff = Backoff::new(Duration::from_secs(1), Duration::from_secs(30));
        loop {
            tokio::time::sleep(backoff.next()).await;
            if give_up() || attempt() {
                return;
            }
        }
    });
}

/// The addresses of `host` at `port`; a name is looked up off the runtime's threads.
pub(crate) async fn addresses(host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    let host = host.to_owned();
    run("looking up an address", move || {
        (host.as_str(), port).to_socket_addrs().map(Vec::from_iter)
    })
    .await?
}

/// [`addresses`] of a `host:port` text.
pub(crate) async fn addresses_of(hostport: &str) -> io::Result<Vec<SocketAddr>> {
    if let Ok(a) = hostport.parse::<SocketAddr>() {
        return Ok(vec![a]);
    }
    let hostport = hostport.to_owned();
    run("looking up an address", move || {
        hostport.to_socket_addrs().map(Vec::from_iter)
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn refused(_: Job) -> io::Result<()> {
        Err(io::ErrorKind::WouldBlock.into())
    }

    #[tokio::test]
    async fn a_refused_thread_is_the_callers_error() {
        let ran = Arc::new(AtomicUsize::new(0));
        let r = ran.clone();
        let got = run_on(&refused, "a test", move || r.fetch_add(1, Ordering::SeqCst)).await;
        assert_eq!(got.unwrap_err().kind(), io::ErrorKind::WouldBlock);
        assert_eq!(ran.load(Ordering::SeqCst), 0);
        let got = run("a test", || tokio::runtime::Handle::try_current().is_ok()).await;
        assert!(got.unwrap(), "with the runtime entered");
    }

    #[tokio::test]
    async fn detached_work_refused_a_thread_is_tried_again() {
        let tries = AtomicUsize::new(0);
        let spawn = move |job: Job| match tries.fetch_add(1, Ordering::SeqCst) {
            0 => refused(job),
            _ => thread(job),
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        let rt = tokio::runtime::Handle::current();
        detached_on(
            spawn,
            &rt,
            "a test of trying again",
            || false,
            move || {
                let _ = tx.send(());
            },
        );
        let ran = tokio::time::timeout(Duration::from_secs(20), rx).await;
        assert!(matches!(ran, Ok(Ok(()))));
    }

    #[tokio::test]
    async fn a_literal_address_needs_no_lookup() {
        let v4: SocketAddr = "10.0.0.2:443".parse().unwrap();
        let v6: SocketAddr = "[::1]:443".parse().unwrap();
        assert_eq!(addresses("10.0.0.2", 443).await.unwrap(), [v4]);
        assert_eq!(addresses("::1", 443).await.unwrap(), [v6]);
        assert_eq!(addresses_of("[::1]:443").await.unwrap(), [v6]);
    }
}
