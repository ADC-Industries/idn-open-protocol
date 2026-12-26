//! The Node's local MQTT endpoint kept as the machine's settings have it (idn-node.md
//! §N.47.5): started with the link, and one that can't start now (its port taken, its
//! database out of reach) tried again until it does. (It was tried once: the devices of a
//! machine whose port was free a moment later published nowhere until the next start.)

use crate::link::bridge;
use crate::link::client::LinkClient;
use crate::link::modules::MqttConfig;
use idn_common::backoff::Backoff;
use idn_common::sync::LockOk as _;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The waits between two tries: from the first to the longest.
const AGAIN: (Duration, Duration) = (Duration::from_secs(1), Duration::from_secs(60));

/// The local MQTT endpoint of a link: [`Endpoint::look`] starts it.
pub(crate) struct Endpoint {
    node: LinkClient,
    state: PathBuf,
    held: Mutex<Held>,
}

#[derive(Default)]
struct Held {
    /// It runs (until the link's client stops).
    up: bool,
    /// Tried now, by this thread, or waiting for its next try there.
    trying: Option<std::thread::Thread>,
    /// Why it couldn't start, while it is tried again.
    down: Option<String>,
    stopped: bool,
}

impl Endpoint {
    pub(crate) fn new(node: LinkClient, state: PathBuf) -> Arc<Endpoint> {
        Arc::new(Endpoint {
            node,
            state,
            held: Mutex::default(),
        })
    }

    /// Starts it when the settings have it on and it doesn't run: tried here once, then on
    /// a thread of its own until it runs, is off in the settings, or [`stop`](Self::stop).
    /// Never fatal: the link, the outbox and the modules run without it.
    pub(crate) fn look(self: &Arc<Self>) {
        {
            let mut g = self.held.lock_ok();
            if g.up || g.stopped || g.trying.is_some() {
                return;
            }
            g.trying = Some(std::thread::current());
        }
        let Some(on) = self.settings() else {
            // (Off as read now: nothing is held for an endpoint that won't start.)
            self.node.no_downlink();
            self.held.lock_ok().trying = None;
            return;
        };
        if self.try_start(&on) {
            return;
        }
        let me = self.clone();
        let again = std::thread::Builder::new()
            .name("idn-link-mqtt".into())
            .spawn(move || me.keep_trying(on));
        let mut g = self.held.lock_ok();
        match again {
            // (Already up, or off: it took itself out.)
            Ok(t) if g.trying.is_some() => g.trying = Some(t.thread().clone()),
            Ok(_) => {}
            Err(e) => {
                g.trying = None;
                drop(g);
                say(&format!("the local MQTT endpoint isn't tried again: {e}"));
            }
        }
    }

    /// Why it doesn't run, while it is tried again.
    pub(crate) fn down(&self) -> Option<String> {
        self.held.lock_ok().down.clone()
    }

    /// No more tries (the link stops; one that runs ends with its client).
    pub(crate) fn stop(&self) {
        let mut g = self.held.lock_ok();
        g.stopped = true;
        g.down = None;
        if let Some(t) = g.trying.take() {
            t.unpark();
        }
    }

    /// The endpoint's settings as the machine's files have them now, when it is on.
    fn settings(&self) -> Option<MqttConfig> {
        crate::link::modules::load(&self.state)
            .settings
            .mqtt
            .filter(|m| m.enabled)
    }

    fn keep_trying(&self, mut on: MqttConfig) {
        let mut waits = Backoff::new(AGAIN.0, AGAIN.1);
        loop {
            let end = Instant::now() + waits.next();
            loop {
                if self.held.lock_ok().stopped {
                    return;
                }
                let left = end.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                std::thread::park_timeout(left);
            }
            // (As the settings have it by now: another port given, or turned off. Files
            // that can't be read now say nothing.)
            let now = crate::link::modules::load(&self.state);
            match now.settings.mqtt {
                Some(m) if m.enabled => on = m,
                None if !now.warnings.is_empty() => {}
                _ => {
                    let mut g = self.held.lock_ok();
                    g.trying = None;
                    g.down = None;
                    return;
                }
            }
            if self.try_start(&on) {
                return;
            }
        }
    }

    /// One try; whether it runs. A failure is said once for each reason.
    fn try_start(&self, on: &MqttConfig) -> bool {
        match bridge::start(&self.node, &self.state, on) {
            Ok(addr) => {
                let stopped = {
                    let mut g = self.held.lock_ok();
                    g.up = true;
                    g.trying = None;
                    g.down = None;
                    g.stopped
                };
                if stopped {
                    // (Stopped during the try: its database let go of with the outbox.)
                    self.node.close_outbox();
                } else {
                    say(&format!("local MQTT on {addr}"));
                }
                true
            }
            Err(e) => {
                // What is sent down isn't held for it any longer.
                self.node.no_downlink();
                let why = e.to_string();
                let new = {
                    let mut g = self.held.lock_ok();
                    let new = !g.stopped && g.down.as_ref() != Some(&why);
                    if !g.stopped {
                        g.down = Some(why.clone());
                    }
                    new
                };
                if new {
                    say(&format!(
                        "no local MQTT endpoint for now: {why}; tried again until it starts{}",
                        self.instead(on, &e)
                    ));
                }
                false
            }
        }
    }

    /// With the loopback port taken by another program: how to give it another.
    fn instead(&self, on: &MqttConfig, e: &io::Error) -> String {
        let at = on.loopback.as_deref().unwrap_or(bridge::default_loopback(
            &self.state,
            self.node.sites().site_manager_beside(),
        ));
        if e.kind() != io::ErrorKind::AddrInUse || !e.to_string().starts_with(at) {
            return String::new();
        }
        // Another port than the one taken (it said 1885 when 1885 was taken).
        let how = match bridge::other_loopback(at) {
            Some(p) => format!("set [mqtt] loopback = \"127.0.0.1:{p}\" (free now)"),
            None => {
                "set [mqtt] loopback = \"127.0.0.1:PORT\", a port no other program uses,".to_owned()
            }
        };
        format!(
            ". Another program has the port (a Site Manager on this machine?): {how} in \
             node.toml, or turn the module off"
        )
    }
}

fn say(m: &str) {
    idn_open_protocol::log::log(&format!("link: {m}"));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client(dir: &std::path::Path) -> LinkClient {
        LinkClient::start(crate::link::client::LinkConfig {
            state_dir: dir.to_path_buf(),
            name: "PC".into(),
            version: "0".into(),
            sites: None,
            settings: None,
            carrier: None,
        })
        .unwrap()
    }

    /// The port taken at the start: why is known, and the endpoint runs by itself once the
    /// port is free. A stop ends the tries at once.
    #[test]
    fn a_taken_port_is_tried_again() {
        let d = idn_common::testing::TempDir::new("idn-node-mqtt-again");
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let at = taken.local_addr().unwrap().to_string();
        std::fs::write(
            d.join("node.toml"),
            format!("[mqtt]\nenabled = true\nloopback = \"{at}\"\n"),
        )
        .unwrap();
        let node = client(d.path());
        let e = Endpoint::new(node.clone(), d.to_path_buf());
        e.look();
        assert!(e.down().is_some_and(|why| why.contains(&at)));
        drop(taken);
        let end = Instant::now() + Duration::from_secs(20);
        while e.down().is_some() {
            assert!(Instant::now() < end, "still down: {:?}", e.down());
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(e.held.lock_ok().up);
        assert!(std::net::TcpStream::connect(&at).is_ok());
        e.stop();
        node.stop();
        node.close_outbox();
        node.let_go();
    }

    /// An address the network reaches, written into the file by hand: the endpoint, which
    /// asks for no login, doesn't listen there, and says why.
    #[test]
    fn an_open_endpoint_for_the_network_does_not_start() {
        let d = idn_common::testing::TempDir::new("idn-node-mqtt-open");
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = free.local_addr().unwrap().port();
        drop(free);
        std::fs::write(
            d.join("node.toml"),
            format!("[mqtt]\nenabled = true\nloopback = \"0.0.0.0:{port}\"\n"),
        )
        .unwrap();
        let node = client(d.path());
        let e = Endpoint::new(node.clone(), d.to_path_buf());
        e.look();
        let why = e.down().expect("it doesn't run");
        assert!(why.contains("[mqtt] loopback"), "{why}");
        assert!(std::net::TcpStream::connect(("127.0.0.1", port)).is_err());
        e.stop();
        node.stop();
        node.close_outbox();
        node.let_go();
    }

    /// Off in the settings: nothing is tried, and nothing is a problem.
    #[test]
    fn an_endpoint_that_is_off_is_not_tried() {
        let d = idn_common::testing::TempDir::new("idn-node-mqtt-off");
        let node = client(d.path());
        let e = Endpoint::new(node.clone(), d.to_path_buf());
        e.look();
        let g = e.held.lock_ok();
        assert!(!g.up && g.trying.is_none() && g.down.is_none());
        drop(g);
        node.stop();
        node.close_outbox();
        node.let_go();
    }
}
