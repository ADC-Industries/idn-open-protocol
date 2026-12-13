//! Helpers shared by integration tests.
#![allow(dead_code)] // (each test file uses some of these)

use idn_open_protocol::node::Node;
use idn_authority::{Authority, AuthorityEvent, JoinRequest};
use std::path::Path;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

/// A TCP port free on this machine now.
#[allow(unused_imports)] // (not every test file of the crate binds a port)
pub use idn_common::testing::test_port as free_port;

/// How long [`poll`] waits between tries.
const STEP: Duration = Duration::from_millis(100);

/// Tries `f` every 100 ms until it gives `Ok`, for at most `within`: its value. Past
/// `within` the test fails with the last `Err`, which says what was waited for and what
/// was seen last. For a wait whose failure says more than
/// [`idn_common::testing::wait_for`]'s name, or that gives back what it waited for.
#[track_caller]
pub fn poll<T>(within: Duration, f: impl FnMut() -> Result<T, String>) -> T {
    poll_every(within, STEP, f)
}

/// [`poll`] with `step` between tries (zero for a `f` that blocks a while itself, as
/// one waiting for an event does).
#[track_caller]
pub fn poll_every<T>(
    within: Duration,
    step: Duration,
    mut f: impl FnMut() -> Result<T, String>,
) -> T {
    let end = Instant::now() + within;
    loop {
        match f() {
            Ok(v) => return v,
            Err(e) if Instant::now() >= end => panic!("waited {within:?}: {e}"),
            Err(_) => std::thread::sleep(step),
        }
    }
}

/// The next event of `authority`'s that `pick` takes (each one not taken is dropped),
/// within `secs`; else the test fails saying `what`.
#[track_caller]
pub fn event<T>(
    authority: &Authority,
    secs: u64,
    what: &str,
    mut pick: impl FnMut(AuthorityEvent) -> Option<T>,
) -> T {
    // (`recv` waits up to 200 ms itself: no pause between tries.)
    poll_every(Duration::from_secs(secs), Duration::ZERO, || {
        authority
            .recv(Duration::from_millis(200))
            .and_then(&mut pick)
            .ok_or_else(|| what.to_owned())
    })
}

/// The machine `fp`'s join request at `authority`, within 15 s.
#[track_caller]
pub fn join_request(authority: &Authority, fp: &str) -> JoinRequest {
    event(authority, 15, "no join request", |e| match e {
        AuthorityEvent::JoinRequested(r) if r.fingerprint == fp => Some(r),
        _ => None,
    })
}

/// The Node process, stopped however the test ends (a failed assertion included).
pub struct Kill(Child, String);

impl Drop for Kill {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
        let _ = std::fs::remove_file(&self.1);
    }
}

/// The Node started on `endpoint` with its state in `state`, once it answers there.
pub fn start(endpoint: &str, state: &Path) -> Kill {
    // A free port can be taken by another test's Node before this one binds it: that
    // Node exits, and a new port is tried (three times).
    for _ in 0..3 {
        let mut child = Command::new(env!("CARGO_BIN_EXE_idn-node"))
            .env("IDN_CLOCK", "off") // no PTP on the host network from tests
            .args(["run", "--user", "--state"])
            .arg(state)
            .args([
                "--endpoint",
                endpoint,
                "--panel-port",
                &free_port().to_string(),
            ])
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let end = Instant::now() + Duration::from_secs(10);
        while Instant::now() < end && child.try_wait().ok().flatten().is_none() {
            if Node::connect_to(endpoint, "probe").is_ok() {
                return Kill(child, endpoint.to_owned());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = child.kill();
        let _ = child.wait();
    }
    panic!("the Node at {endpoint} didn't start");
}
