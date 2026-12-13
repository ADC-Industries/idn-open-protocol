//! The responder: answers on the device's interface, announces and says goodbye (RFC 6762,
//! §2), on IDN's shared responder engine (`idn_open_protocol::discovery::engine`).

use super::*;

/// The responses a [`Responder`] hears, for a browser in the same program, and its socket.
pub use idn_open_protocol::discovery::engine::Heard;

/// The answer to a query (§2.1): datagrams of the answers (and their additional records)
/// for each question this device can answer, and whether any asked for a unicast reply
/// (the QU bit). `None` when nothing is ours. As the responder answers it (the engine's
/// answer under `engine::Rules::DEVICE`).
pub fn answer(
    q: &dns::Message,
    services: &[Service],
    host: &str,
    ip: Ipv4Addr,
) -> Option<(Vec<Vec<u8>>, bool)> {
    // A response heard is never answered: told before the record set is built.
    if q.is_response() {
        return None;
    }
    let rules = engine::Rules::DEVICE;
    let a = engine::answer(q, &record_set(services, host, ip), &rules);
    if a.is_empty() {
        return None;
    }
    let unicast = a.unicast;
    Some((engine::datagrams(q, a, false, &rules), unicast))
}

/// How the device's responder runs: on its one interface, with a host name of its own,
/// each change announced twice a second apart, answering as it always did
/// (`engine::Rules::DEVICE`) and hearing only its own interface's group (bug run K3-1).
fn config(ip: Ipv4Addr) -> engine::Config {
    engine::Config {
        interfaces: engine::Interfaces::One(ip),
        shared_host: false,
        repeats: 2,
        reannounce: None,
        rescan: Duration::from_secs(5),
        rules: engine::Rules::DEVICE,
        own_groups_only: true,
        refresh_all: false,
        thread_name: "idn-aoip-mdns".into(),
    }
}

/// The responder: answers on the interface `ip`, announces at start (twice, a second
/// apart) and says goodbye to what goes ([`Responder::set`]) and at the end (drop).
pub struct Responder {
    engine: engine::Engine,
}

impl Responder {
    /// Starts answering for `services` under the host label `host` on the interface `ip`.
    pub fn start(ip: Ipv4Addr, host: String, services: Vec<Service>) -> io::Result<Responder> {
        Ok(Responder {
            engine: engine::Engine::start(config(ip), host, entries(&services))?,
        })
    }

    /// The responses heard on its socket, from now on, and the socket (bug run I3-12).
    pub fn tap(&self) -> Heard {
        self.engine.tap()
    }

    /// The services now (a rename, a channel renamed, a flow): goodbyes for the instances
    /// that went, the new and changed ones announced (their SRV and TXT flush the old),
    /// twice a second apart (RFC 6762 §8.3). An instance whose TXT changed (a channel
    /// joining a multicast flow) isn't said goodbye to (bug run I3-4: controllers saw the
    /// channel go and come back).
    pub fn set(&self, services: Vec<Service>, host: String) {
        self.engine.set(entries(&services), host);
    }

    /// Holds `group` for this device (§2.6): its `in-addr.local` A record answered (with
    /// this process's marker) and announced.
    pub fn reserve(&self, group: Ipv4Addr) {
        self.engine
            .hold(reservation(group, 120), vec![origin_marker()]);
    }

    /// Lets `group` go (a goodbye).
    pub fn release(&self, group: Ipv4Addr) {
        self.engine.let_go(reservation(group, 0));
    }
}
