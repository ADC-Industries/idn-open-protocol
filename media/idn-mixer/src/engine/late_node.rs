//! The IDN Node reached after the desk's start (§M.5.3): a desk whose outputs take no
//! receiver, as its Node hadn't answered, gives them the Node's encryption, and takes the
//! rest of the Node's as at a start: its inputs from the routing matrix, the site's tokens,
//! its events' way to the Site Manager. (The site's clock comes with the connection to the
//! Node, for the whole program: the desk's clock looks for it each second.)

use super::*;
use idn_open_protocol::secure::SecureConfig;
use std::sync::OnceLock;

/// The Node that answered after the start, once it has.
pub(super) type NodeCell = Arc<OnceLock<Arc<Node>>>;

/// What a desk that waits for its Node takes from it once it answers.
pub(super) struct LateNode {
    /// Its outputs still take no receiver (the state's `waiting_for_node`).
    outputs: AtomicBool,
    /// Something of the Node's is still to be taken: the outputs' encryption, or the inputs.
    any: AtomicBool,
    /// Takings take turns here.
    turn: Mutex<()>,
    /// The Node's encryption, the first given.
    secure: Mutex<Option<SecureConfig>>,
    /// The Node itself, the first given (kept for as long as the desk runs).
    pub(super) node: NodeCell,
}

impl LateNode {
    pub(super) fn new(cfg: &ConsoleConfig) -> LateNode {
        let waits = waits_for_node(cfg);
        LateNode {
            outputs: AtomicBool::new(waits),
            any: AtomicBool::new(waits),
            turn: Mutex::new(()),
            secure: Mutex::new(None),
            node: NodeCell::default(),
        }
    }

    /// Whether its outputs still take no receiver.
    pub(super) fn waits(&self) -> bool {
        self.outputs.load(Ordering::Acquire)
    }
}

/// The desk's Node: the one it started with, else the one that answered after the start. None
/// for an offline desk, which has only the tokens and the encryption of one.
pub(super) fn node(sh: &Shared) -> Option<&Arc<Node>> {
    let late = || sh.late_node.node.get().filter(|_| !sh.cfg.offline);
    sh.cfg.node.as_ref().or_else(late)
}

/// Whether the desk's inputs from the routing matrix are still to come, its Node not having
/// answered: which channels have one isn't known yet.
pub(super) fn waits_for_routes(sh: &Shared) -> bool {
    !sh.cfg.offline && sh.late_node.any.load(Ordering::Acquire)
}

/// Waits until the desk is a routable receiver on its Node; false once the desk stops.
pub(super) fn wait_for_receiver(sh: &Shared) -> bool {
    while !sh.stop.load(Ordering::Relaxed) {
        if sh.receiver.lock_ok().is_some() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    false
}

/// The encryption the desk's connections are opened with now: a Node's that answered after
/// the start, else what it started with.
pub(super) fn secure(sh: &Shared) -> Option<SecureConfig> {
    let late = sh.late_node.secure.lock_ok().clone();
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
    /// Whether the desk started without its IDN Node ([`waiting_config`]) and hasn't taken all
    /// of it yet: give it the Node with [`take_node`](Self::take_node). (The state's
    /// `waiting_for_node` is of the outputs alone: they take no receiver meanwhile.)
    pub fn waits_for_node(&self) -> bool {
        self.shared.late_node.any.load(Ordering::Acquire)
    }

    /// The machine's IDN Node, reached after the start: a desk that waits for it
    /// ([`waits_for_node`](Self::waits_for_node)) takes what one started with it has, with
    /// nothing that runs interrupted. Its outputs take the Node's encryption and let receivers
    /// in; it is the Node's routable receiver, its inputs coming from the routing matrix; the
    /// site's tokens are taken ([`token_check`](Self::token_check)); its events and folders
    /// are told through the Node. Its clock follows the site's within about a second of the
    /// Node's being usable, as the desk's `clock` setting says. The machine's sound rate and
    /// the interface of the IEM flow's multicast copy come with the next start. An offline desk
    /// takes the encryption and the tokens only. Any other desk stays as it is.
    ///
    /// When something can't be taken (an output, or the Node has another receiver of the
    /// desk's name) the rest is, and the desk goes on waiting: call this again later (the first
    /// Node given is kept).
    pub fn take_node(&self, node: Arc<Node>) -> io::Result<()> {
        self.take_late(node.secure_config(), Some(node))
    }

    /// The same as [`take_node`](Self::take_node), which it was before a desk took more of its
    /// Node than the encryption.
    pub fn take_encryption(&self, node: Arc<Node>) -> io::Result<()> {
        self.take_node(node)
    }

    pub(super) fn take_late(
        &self,
        secure: SecureConfig,
        node: Option<Arc<Node>>,
    ) -> io::Result<()> {
        let sh = &self.shared;
        let late = &sh.late_node;
        let _turn = late.turn.lock_ok();
        if !self.waits_for_node() {
            return Ok(());
        }
        let secure = late.secure.lock_ok().get_or_insert(secure).clone();
        // (The tokens are checked with it from here on.)
        if let Some(n) = node
            && late.node.set(n).is_ok()
            && sh.cfg.node.is_none()
            && let Some(n) = self::node(sh)
        {
            sh.events.log.to_node(n.clone());
            self.tell_folders();
        }
        let outputs = if late.waits() {
            self.secure_outputs(secure)
        } else {
            Ok(())
        };
        let inputs = self.take_inputs().map_err(|e| {
            io::Error::new(e.kind(), format!("no inputs from the routing matrix: {e}"))
        });
        let all = outputs.and(inputs);
        if all.is_ok() {
            late.any.store(false, Ordering::Release);
        }
        sh.version.bump();
        all
    }

    /// The outputs given `secure`, where they are.
    fn secure_outputs(&self, secure: SecureConfig) -> io::Result<()> {
        let sh = &self.shared;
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
        sh.late_node.outputs.store(false, Ordering::Release);
        Ok(())
    }

    /// The desk made a routable receiver on its Node, unless it is one.
    fn take_inputs(&self) -> io::Result<()> {
        if self.router.get().is_some() {
            return Ok(());
        }
        let sh = &self.shared;
        if let Some(r) = startup::router(sh, &sh.input, sh.said.io().0)? {
            let _ = self.router.set(r);
        }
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
        c.take_late(site(), None).unwrap();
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
    /// A desk that waits for its Node has a front for the site's tokens from the start, which
    /// refuses each until the Node is there; one that never had a Node to wait for has none.
    #[test]
    fn a_waiting_desk_checks_tokens_from_the_start() {
        let start = |secure| {
            Console::start(ConsoleConfig {
                name: "Late tokens desk".into(),
                mdns: Some(false),
                secure,
                ..Default::default()
            })
            .unwrap()
        };
        let check = start(Some(waiting_config())).token_check().unwrap();
        assert!(!check.available());
        assert!(check.check("a.token").is_err());
        assert!(start(None).token_check().is_none());
    }

    /// While the desk waits for its Node no channel is placed (which of them have a route
    /// isn't known: a switcher's output kept on one would go to main), but for those its host
    /// feeds. One that waits for none places them all.
    #[test]
    fn a_waiting_desk_places_only_the_channels_its_host_feeds() {
        let start = |secure| {
            Console::start(ConsoleConfig {
                name: "Late places desk".into(),
                channels: 4,
                mdns: Some(false),
                secure,
                ..Default::default()
            })
            .unwrap()
        };
        let shown = |c: &Console| -> Vec<Option<bool>> {
            update_routed(&c.shared);
            c.settings().channels.iter().map(|c| c.shown).collect()
        };
        let c = start(Some(waiting_config()));
        assert_eq!(shown(&c), [None; 4]);
        c.feed("clip", 3, 48_000, &[vec![0.0; 480]]).unwrap();
        assert_eq!(shown(&c), [None, None, Some(true), None]);
        assert_eq!(shown(&start(None)), [Some(true); 4]);
    }

    /// While the desk waits for its Node the channels in use are those its settings have on
    /// the desk (both of a linked pair, by its first) and those its host feeds: not every one.
    #[test]
    fn a_waiting_desk_says_only_its_placed_channels_are_in_use() {
        let c = Console::start(ConsoleConfig {
            name: "Late active desk".into(),
            channels: 6,
            mdns: Some(false),
            secure: Some(waiting_config()),
            ..Default::default()
        })
        .unwrap();
        let active = || -> Vec<bool> {
            update_routed(&c.shared);
            let d = c.shared.desk.lock_ok();
            (0..6).map(|i| d.active(i)).collect()
        };
        assert_eq!(active(), [false; 6]);
        c.channel(1, &json!({"shown": true})).unwrap();
        c.channel(2, &json!({"shown": false})).unwrap();
        c.channel(3, &json!({"shown": true, "link": true})).unwrap();
        assert_eq!(active(), [true, false, true, true, false, false]);
        c.feed("clip", 6, 48_000, &[vec![0.0; 480]]).unwrap();
        // (The feed's channel is placed by the first look, and in use from it on.)
        assert_eq!(active(), [true, false, true, true, false, true]);
    }
}
