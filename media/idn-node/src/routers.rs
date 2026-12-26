//! The machine's routers (N7, idn-node.md §N.29), run in the Node's own process: a thread
//! that follows the `routers` setting about once a second with a [`RouterSet`]. Switching
//! one moves its receivers without restarting anything (§1.8); a router that ends leaves
//! its receivers where they were.
//!
//! How each is doing goes to the Node ([`NodeCore::set_routers_now`]): its status lists
//! them, the running ones are registered as outputs (the status's programs and the report
//! to the Site Manager), and they keep the machine awake.

use crate::server::{NodeCore, RouterNow, RouterNowState};
use idn_common::backoff::Backoff;
use idn_open_protocol::api::{Publisher, PublisherConfig, RouterSet, RouterState};
use idn_open_protocol::secure::{SecureConfig, SiteKey, StickyStore};
use idn_open_protocol::trust::Enrollment;
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// What the routers' publisher is made from: the machine's name, Discovery Server and
/// interface, "require encryption", and its site membership and passphrase key (by
/// identity). A change starts them all again under the new name, on the new network, or
/// with the new trust.
#[derive(Clone, PartialEq, Eq)]
struct Machine {
    name: String,
    server: Option<String>,
    interface: Option<Ipv4Addr>,
    require: bool,
    enrollment: Option<usize>,
    key: Option<usize>,
}

/// The publisher that couldn't start: why, when it is tried again, and the waits (1 s
/// growing to a minute; from the start again once it starts or the machine changes).
struct PublisherFailed {
    error: String,
    retry: Instant,
    waits: Backoff,
}

/// Starts the routers' thread; it ends them and returns once `stop` is set.
pub(crate) fn start(core: Arc<NodeCore>, stop: Arc<AtomicBool>) -> std::io::Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("idn-node-routers".into())
        .spawn(move || run(&core, &stop))
}

fn run(core: &Arc<NodeCore>, stop: &AtomicBool) {
    let mut routers: Option<(Machine, RouterSet)> = None;
    let mut failed: Option<PublisherFailed> = None;
    // The last states told to the Node (told again only when they change).
    let mut told: Option<Vec<(String, RouterState)>> = None;
    let mut last_machine: Option<Machine> = None;
    while !stop.load(Ordering::Relaxed) {
        let s = core.settings();
        let trust = (core.enrollment(), core.site_key());
        let machine = Machine {
            name: s.name.clone(),
            server: s.server.clone().filter(|v| !v.is_empty()),
            interface: s.interface.as_deref().and_then(|i| i.parse().ok()),
            require: s.require,
            enrollment: trust.0.as_ref().map(|e| Arc::as_ptr(e) as usize),
            key: trust.1.as_ref().map(|k| Arc::as_ptr(k) as usize),
        };
        // The machine changed: a publisher that failed is tried again at once.
        if last_machine.as_ref() != Some(&machine) {
            failed = None;
        }
        // None set, or the machine changed: the ones running end (logged).
        if (s.routers.routers.is_empty() || routers.as_ref().is_some_and(|(m, _)| *m != machine))
            && let Some((_, mut set)) = routers.take()
        {
            set.apply(&[]);
        }
        if s.routers.routers.is_empty() {
            failed = None;
        } else {
            if routers.is_none() && failed.as_ref().is_none_or(|f| Instant::now() >= f.retry) {
                match publisher(core, &machine, trust) {
                    Ok(p) => {
                        let log = core.clone();
                        let set =
                            RouterSet::new(&p).log_to(move |l| log.log(&format!("Routers: {l}")));
                        routers = Some((machine.clone(), set));
                        failed = None;
                    }
                    Err(e) => {
                        let error = e.to_string();
                        let f = failed.get_or_insert_with(|| PublisherFailed {
                            error: String::new(),
                            retry: Instant::now(),
                            waits: Backoff::new(Duration::from_secs(1), Duration::from_secs(60)),
                        });
                        let wait = f.waits.next();
                        f.retry = Instant::now() + wait;
                        // Logged once until the reason changes.
                        if f.error != error {
                            core.log(&format!(
                                "Routers: can't announce them: {error} (trying again in {} s)",
                                wait.as_secs()
                            ));
                        }
                        f.error = error;
                    }
                }
            }
            if let Some((_, set)) = &mut routers {
                set.apply(&s.routers.routers);
            }
        }
        // How each is doing: the set's, or every one set failing with the publisher.
        let now: Vec<(String, RouterState)> = match (&routers, &failed) {
            (Some((_, set)), _) => set.states(),
            (None, Some(f)) => s
                .routers
                .routers
                .iter()
                .map(|(name, _)| {
                    (
                        name.clone(),
                        RouterState::Failed {
                            error: format!("can't announce the routers: {}", f.error),
                            retry: f.retry,
                        },
                    )
                })
                .collect(),
            (None, None) => Vec::new(),
        };
        if told.as_ref() != Some(&now) {
            core.set_routers_now(now.iter().map(router_now).collect());
            told = Some(now);
        }
        last_machine = Some(machine);
        for _ in 0..10 {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    if let Some((_, mut set)) = routers {
        set.apply(&[]);
    }
    core.set_routers_now(Vec::new());
}

/// A router's state as the Node keeps it: the next try in Unix seconds.
fn router_now((name, state): &(String, RouterState)) -> RouterNow {
    RouterNow {
        name: name.clone(),
        state: match state {
            RouterState::Running { full_name, port } => RouterNowState::Running {
                full_name: full_name.clone(),
                port: *port,
            },
            RouterState::Failed { error, retry } => RouterNowState::Failed {
                error: error.clone(),
                retry_at: idn_common::epoch::secs()
                    + retry.saturating_duration_since(Instant::now()).as_secs(),
            },
        },
    }
}

/// The routers' publisher: what a program connected to the Node gets from it (its name,
/// Discovery Server, interface, `link/1` identity and site trust, §N.1), here from the
/// Node itself.
fn publisher(
    core: &NodeCore,
    machine: &Machine,
    (enrollment, key): (Option<Arc<Enrollment>>, Option<Arc<SiteKey>>),
) -> std::io::Result<Publisher> {
    Publisher::new(PublisherConfig {
        host_name: Some(machine.name.clone()).filter(|n| !n.is_empty()),
        discovery_server: machine.server.clone(),
        interface: machine.interface,
        link: Some(core.link_config()),
        secure: Some(SecureConfig {
            // Enrolled, the membership's passphrase key, live; else the machine's own.
            key: key.filter(|_| enrollment.is_none()),
            site: enrollment,
            // The site's `secure.require` is read from the membership at each connection
            // ([`SecureConfig::requires`]); the machine's own setting starts them again.
            require: machine.require,
            sticky: StickyStore::of_program(core.state_dir(), "idn-node"),
            input_scope: None,
        }),
        ..Default::default()
    })
}
