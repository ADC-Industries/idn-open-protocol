//! What is announced of an input's source (the site's list, else mDNS) while the source is
//! silent or lost: a program that starts again says so there, often on another port, before
//! anything else tells this input.

use super::*;
use crate::discovery::{BrowserConfig, shared};

/// How often the list is looked at.
const EVERY: Duration = Duration::from_millis(50);

/// By then the list has said what it holds: a source that comes after it has just been
/// announced.
const SETTLED: Duration = Duration::from_secs(1);

/// The source as it is announced now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Announced {
    pub(super) addr: SocketAddr,
    /// Which run of its program announces it ([`crate::ext::run_token`]); `None`: not said.
    pub(super) run: Option<String>,
    /// Whether it offers the IDN link.
    pub(super) link: bool,
    /// The Discovery Server's list has it; else it was heard by mDNS. (Both can be while there is
    /// a list: what was heard before it was there is still passed on for a while.)
    pub(super) listed: bool,
    /// It left the list, or wasn't in it for [`SETTLED`]: announced just now, not left over
    /// from a program that died.
    pub(super) fresh: bool,
    /// This run was first announced once the list had said what it holds. One that was in it
    /// already may be another sender of the same name, or left over from before the session.
    pub(super) new: bool,
}

/// A thread that passes on each new announcement of the source as `Incoming::Announced`,
/// until dropped. It runs only while the source is silent or lost, so an input that receives
/// costs nothing here.
pub(super) struct Watch(Arc<AtomicBool>);

impl Drop for Watch {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

impl Watch {
    pub(super) fn start(cfg: &InputConfig, tx: Inbox) -> Watch {
        let stop = Arc::new(AtomicBool::new(false));
        let ended = stop.clone();
        let source = cfg.source.clone();
        let look = BrowserConfig {
            interface: cfg.interface,
            discovery_server: cfg.discovery_server.clone(),
            secure: cfg.secure.clone(),
            mdns_fallback: None,
        };
        // (Without the thread, the usual looks find the source, a second or two later.)
        let _ = std::thread::Builder::new()
            .name("idn-source-news".into())
            .spawn(move || {
                // Started and ended on this thread: both may wait for the network.
                let Ok(browser) = shared(look) else {
                    return;
                };
                let (started, mut told, mut left) = (Instant::now(), None, false);
                // The runs seen, and whether each was new then.
                let mut runs: Vec<(Option<String>, bool)> = Vec::new();
                while !ended.load(Ordering::Relaxed) {
                    // (Not the browser's events: they are for the program that shares it.)
                    let now = browser.named(&source).and_then(|(s, listed)| {
                        Some((
                            s.socket_addr()?,
                            crate::ext::run_announced(&s).map(str::to_owned),
                            s.offers("link"),
                            listed,
                        ))
                    });
                    match now {
                        None => (told, left) = (None, left || told.is_some()),
                        now if now == told => {}
                        Some((addr, run, link, listed)) => {
                            let settled = started.elapsed() >= SETTLED;
                            let new = match runs.iter().find(|(r, _)| *r == run) {
                                Some((_, new)) => *new,
                                None => {
                                    runs.push((run.clone(), settled));
                                    settled
                                }
                            };
                            let news = Announced {
                                addr,
                                run: run.clone(),
                                link,
                                listed,
                                fresh: told.is_none() && (left || settled),
                                new,
                            };
                            if tx.send(Incoming::Announced(news)).is_err() {
                                return;
                            }
                            (told, left) = (Some((addr, run, link, listed)), false);
                        }
                    }
                    std::thread::sleep(EVERY);
                }
            });
        Watch(stop)
    }
}
