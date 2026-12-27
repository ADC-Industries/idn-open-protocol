//! The IDN Node reached after the desk's start (§M.5.3): a desk whose outputs take no
//! receiver, as its Node hadn't answered, gives them the Node's encryption.

use super::*;
use idn_open_protocol::secure::SecureConfig;

/// What a desk that waits for its Node takes from it once it answers.
pub(super) struct LateNode {
    /// Its outputs still take no receiver (the state's `waiting_for_node`).
    waiting: AtomicBool,
    /// The Node's encryption, and the Node itself (kept for as long as the desk runs).
    taken: Mutex<Option<(SecureConfig, Option<Arc<Node>>)>>,
}

impl LateNode {
    pub(super) fn new(cfg: &ConsoleConfig) -> LateNode {
        LateNode {
            waiting: AtomicBool::new(waits_for_node(cfg)),
            taken: Mutex::new(None),
        }
    }

    pub(super) fn waits(&self) -> bool {
        self.waiting.load(Ordering::Acquire)
    }
}

/// The encryption the desk's connections are opened with now: a Node's that answered after
/// the start, else what it started with.
pub(super) fn secure(sh: &Shared) -> Option<SecureConfig> {
    let late = sh.late_node.taken.lock_ok().as_ref().map(|t| t.0.clone());
    late.or_else(|| sh.cfg.secure.clone())
}

/// The desk's own publisher, with the encryption of `cfg`.
pub(super) fn publisher(cfg: &ConsoleConfig) -> io::Result<Publisher> {
    Publisher::new(PublisherConfig {
        mdns: cfg.mdns,
        secure: cfg.secure.clone(),
        discovery_server: cfg.discovery_server.clone(),
        ..offline::publisher(cfg)
    })
}

impl Console {
    /// Whether its outputs take no receiver because the IDN Node hasn't answered yet
    /// ([`waiting_config`]); the state's `waiting_for_node`.
    pub fn waits_for_node(&self) -> bool {
        self.shared.late_node.waits()
    }

    /// The machine's IDN Node, reached after the start: the outputs of a desk that waits for
    /// it ([`waits_for_node`](Self::waits_for_node)) take its encryption and let receivers
    /// in, with nothing that runs interrupted. The rest of the Node's (inputs from the
    /// routing matrix, the site's clock and tokens) comes with the desk's next start. Any
    /// other desk stays as it is. When an output can't take it, the desk goes on waiting:
    /// call this again later (the first Node given is kept).
    pub fn take_encryption(&self, node: Arc<Node>) -> io::Result<()> {
        self.take_secure(node.secure_config(), Some(node))
    }

    pub(super) fn take_secure(
        &self,
        secure: SecureConfig,
        node: Option<Arc<Node>>,
    ) -> io::Result<()> {
        let sh = &self.shared;
        if !sh.late_node.waits() {
            return Ok(());
        }
        let secure = {
            let mut taken = sh.late_node.taken.lock_ok();
            taken.get_or_insert((secure, node)).0.clone()
        };
        let cfg = ConsoleConfig {
            secure: Some(secure),
            ..sh.cfg.clone()
        };
        let own = publisher(&cfg)?;
        let endpoints = offline::endpoint_publisher(&cfg)?;
        // (Its own output's names are told again: they went to no Node before.)
        let desk = sh.out.take_site(&own);
        sh.origin.lock_ok().clear();
        problems::tell_origin(sh);
        let given = sh
            .endpoints
            .take_site(&sh.cfg.name, endpoints.as_ref().unwrap_or(&own));
        // (The IEM flow's output is made again by its own thread: it had no receiver.)
        sh.iem.set_publisher(own);
        desk.and(given)?;
        sh.late_node.waiting.store(false, Ordering::Release);
        sh.version.bump();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_open_protocol::input::{Input, InputConfig, InputEvent};

    /// Once the Node answers, the desk's output and its endpoints take its encryption where
    /// they are: a receiver with it is let in at the same port, one without is refused; an
    /// endpoint made later has it too.
    #[test]
    fn a_waiting_desks_outputs_take_the_nodes_encryption() {
        let c = Console::start(ConsoleConfig {
            name: "Late Node desk".into(),
            mdns: Some(false),
            secure: Some(waiting_config()),
            ..Default::default()
        })
        .unwrap();
        let add = |name: &str| {
            let id = c
                .endpoint_add(&json!({"name": name, "outputs": [1, 2]}))
                .unwrap();
            c.shared.endpoints.port(&id).unwrap()
        };
        let ports = (c.shared.out.port(), add("Hall"));
        assert!(c.waits_for_node());
        let site = || {
            let mut s = SecureConfig::new("St Mark's AV").unwrap();
            s.require = true;
            s
        };
        c.take_secure(site(), None).unwrap();
        assert!(!c.waits_for_node());
        assert_eq!(c.state()["waiting_for_node"], false);
        assert_eq!(c.shared.out.port(), ports.0);
        assert_eq!(c.shared.endpoints.port("e1"), Some(ports.1));
        let later = add("Lobby");
        for port in [ports.0, ports.1, later] {
            let i = Input::open(InputConfig {
                secure: Some(site()),
                ..InputConfig::new(&format!("127.0.0.1:{port}"))
            })
            .unwrap();
            idn_common::testing::wait_for("encrypted", Duration::from_secs(20), || {
                let _ = i.recv(Duration::from_millis(50));
                i.stats().encrypted
            });
        }
        let plain = Input::open(InputConfig::new(&format!("127.0.0.1:{}", ports.0))).unwrap();
        let until = Instant::now() + Duration::from_secs(2);
        while Instant::now() < until {
            let e = plain.recv(Duration::from_millis(100));
            assert!(!matches!(e, Some(InputEvent::Audio(_))));
        }
    }
}
