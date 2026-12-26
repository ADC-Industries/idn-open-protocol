//! A Node's local MQTT endpoint (idn-site-manager.md §SM.6.4): a broker on loopback (and, with a login, on the
//! plant's network) for the machine's programs and devices, bridged over the link: what
//! they publish goes up (`idn/<machine>/local/<topic>` at the Site Manager), and what the
//! application publishes to `idn/<machine>/to/<topic>` comes down and is published here
//! as `<topic>`. Up, it goes through the outbox: kept on disk while the link is down.

use crate::link::client::LinkClient;
use crate::link::modules::MqttConfig;
use crate::link::mqtt::{Broker, Hook, Role, bridge_decode, bridge_encode};
use std::io;
use std::path::Path;

/// Where the endpoint listens when `[mqtt] loopback` isn't set: `127.0.0.1:1883`, or
/// `127.0.0.1:1885` when this Node runs the Site Manager (`[sitemanager] on` in the
/// settings document `node.toml` of its state folder `state`) or the program hosting it
/// runs one beside it (`beside`: `SiteStore::site_manager_beside`), whose site broker takes
/// 1883 on every address (idn-ports.md P.5): on Windows a loopback bind beside it
/// succeeds and takes the machine's own clients from the site broker.
pub fn default_loopback(state: &Path, beside: bool) -> &'static str {
    if beside || runs_site_manager(state) {
        BESIDE_SITE_MANAGER
    } else {
        ALONE
    }
}

/// The endpoint beside a Site Manager on the machine (`ports::NODE_MQTT_LOOPBACK`).
const BESIDE_SITE_MANAGER: &str = "127.0.0.1:1885";
/// The endpoint on a machine without one (`ports::MQTT`).
const ALONE: &str = "127.0.0.1:1883";

/// `[sitemanager] on` in `state/node.toml` (read only: the Node's own load of the file
/// sets aside one it can't parse).
fn runs_site_manager(state: &Path) -> bool {
    crate::server::Settings::peek(&state.join(crate::server::SETTINGS_FILE))
        .sitemanager
        .on
}

/// How long a `to/` message no device subscribed for is held (`IDN_DOWNLINK_HOLD_DAYS`,
/// default 7; 0: until taken).
fn hold_age() -> Option<i64> {
    let days = idn_common::switches::value("IDN_DOWNLINK_HOLD_DAYS")
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(7);
    (days > 0).then_some(days as i64 * 24 * 3600 * 1000)
}

/// `f` on this thread, the runtime told first that it may block (a release of held
/// messages may hold the broker's hold lock a while).
fn blocking<T>(f: impl FnOnce() -> T) -> T {
    use tokio::runtime::{Handle, RuntimeFlavor};
    match Handle::try_current() {
        Ok(h) if h.runtime_flavor() == RuntimeFlavor::MultiThread => tokio::task::block_in_place(f),
        _ => f(),
    }
}

/// Publishes the held messages again (a session subscribed), off the runtime's threads.
async fn release(b: &Broker, hold: Option<i64>) {
    let b = b.clone();
    match tokio::task::spawn_blocking(move || b.release_held(hold)).await {
        Ok(Ok(0)) => {}
        Ok(Ok(n)) => idn_open_protocol::log::log(&format!("mqtt: {n} held message(s) delivered")),
        Ok(Err(e)) => idn_open_protocol::log::log(&format!("mqtt: held messages: {e}")),
        Err(_) => {}
    }
}

/// `work` until it ends or `node` is stopped: the endpoint's tasks end with the Node (they
/// ran on for the life of the process, the ports and the endpoint's database kept, so a
/// Node started again in the process found its own port taken).
async fn until_stopped<T>(node: LinkClient, work: impl std::future::Future<Output = T>) {
    tokio::select! {
        _ = work => {}
        () = node.wait_stopped() => {}
    }
}

/// The clients connecting to `l` served by `broker`, each until `node` is stopped; `open`:
/// without a login (this machine's own).
async fn take_clients(node: LinkClient, broker: Broker, l: tokio::net::TcpListener, open: bool) {
    // One failed accept (a client reset before it was taken, too many open files) isn't
    // the end of the broker: it stopped for good, the panel still saying it listened.
    loop {
        let (s, from) = match l.accept().await {
            Ok(x) => x,
            Err(e) => {
                idn_open_protocol::log::log(&format!("mqtt: a connection not taken: {e}"));
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                continue;
            }
        };
        let b = broker.clone();
        tokio::spawn(until_stopped(node.clone(), async move {
            if open {
                b.serve_open(s, from.to_string()).await
            } else {
                b.serve(s, from.to_string()).await
            }
        }));
    }
}

/// `e` with what it is about in front.
fn of(what: &str, e: io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("{what}: {e}"))
}

/// `[mqtt] loopback` must be an address of this machine alone (`127.0.0.1:1883`,
/// `[::1]:1883`, `localhost:1883`): who connects there gives no login. Any other is refused.
/// (It was bound as written: `0.0.0.0:1883` let the whole network in.)
pub(crate) fn check_loopback(addr: &str) -> io::Result<()> {
    let ours = match addr.parse::<std::net::SocketAddr>() {
        Ok(a) => a.ip().to_canonical().is_loopback(),
        // (No other name: where it leads is for whoever answers for it to say.)
        Err(_) => addr.rsplit_once(':').is_some_and(|(host, port)| {
            host.eq_ignore_ascii_case("localhost") && port.parse::<u16>().is_ok()
        }),
    };
    if ours {
        return Ok(());
    }
    Err(idn_common::err::invalid_input(format!(
        "[mqtt] loopback = {addr:?} must be an address of this machine only (127.0.0.1:PORT, \
         [::1]:PORT or localhost:PORT), it asks for no login: for the network, use [mqtt] \
         listen with a username and a password"
    )))
}

/// Starts the endpoint; where it listens. An error says what couldn't be had (the database,
/// or the address), and leaves nothing of the endpoint behind: it may be started again.
pub fn start(node: &LinkClient, state: &Path, cfg: &MqttConfig) -> io::Result<String> {
    let rt = crate::link::client::runtime();
    let _g = rt.enter();
    let loopback = cfg
        .loopback
        .clone()
        .unwrap_or_else(|| default_loopback(state, node.sites().site_manager_beside()).into());
    check_loopback(&loopback)?;
    let (broker, mut hooks) =
        Broker::open_as(&state.join("mqtt.redb"), Role::Local).map_err(|e| of("mqtt.redb", e))?;
    let l = rt
        .block_on(tokio::net::TcpListener::bind(&loopback))
        .map_err(|e| of(&loopback, e))?;
    // (As bound, too: `localhost` is what the machine's hosts file makes of it.)
    check_loopback(&l.local_addr()?.to_string())?;
    // Everything that can fail before anything runs (the loopback endpoint was
    // up and acknowledging messages nobody took on when the plant's then failed).
    let plant = match &cfg.listen {
        Some(addr) => {
            let (Some(u), Some(p)) = (&cfg.username, &cfg.password) else {
                return Err(io::Error::other(
                    "[mqtt] listen needs a username and a password",
                ));
            };
            // (The only one: a login the settings had before let its devices in for good.)
            broker.only_login(u, p)?;
            Some(
                rt.block_on(tokio::net::TcpListener::bind(addr))
                    .map_err(|e| of(addr, e))?,
            )
        }
        None => None,
    };
    rt.spawn(until_stopped(
        node.clone(),
        take_clients(node.clone(), broker.clone(), l, true),
    ));
    // On the plant's network: with a login only.
    if let Some(l) = plant {
        rt.spawn(until_stopped(
            node.clone(),
            take_clients(node.clone(), broker.clone(), l, false),
        ));
    }
    let filters = if cfg.up.is_empty() {
        vec!["#".to_owned()]
    } else {
        cfg.up.clone()
    };
    let up = node.clone();
    let hold = hold_age();
    let held = broker.clone();
    rt.spawn(until_stopped(node.clone(), async move {
        // Held messages too old are forgotten at the start; the rest wait for a subscriber.
        release(&held, hold).await;
        while let Some(h) = hooks.recv().await {
            if matches!(h, Hook::Subscribed) {
                release(&held, hold).await;
                continue;
            }
            if let Hook::Local { msg: m, saved } = h {
                if !filters
                    .iter()
                    .any(|f| rumqttc::v5::mqttbytes::matches(&m.topic, f))
                {
                    continue; // (not going up: acked as before)
                }
                let n = up.clone();
                let payload = bridge_encode(&m);
                // The device's PUBACK once the outbox (on disk) has it; one it can't take
                // is an error to the device and said in the log.
                let topic = m.topic.clone();
                let r = tokio::task::spawn_blocking(move || n.send(idn_link::mqtt::KIND, payload))
                    .await;
                saved.done(matches!(r, Ok(Ok(_))));
                match r {
                    Ok(Ok(_)) => {}
                    Ok(Err(e)) => {
                        idn_open_protocol::log::log(&format!("mqtt: {topic} not sent up: {e}"))
                    }
                    Err(e) => {
                        idn_open_protocol::log::log(&format!("mqtt: {topic} not sent up: {e}"))
                    }
                }
            }
        }
    }));
    // A file the Site Manager sent, whole and checked (idn-link.md §L.9.2): said on
    // `idn/local/file` (`{"id", "name", "size", "sha256"}`), held until a program takes it.
    {
        let mut files = node.files().events();
        let b = broker.clone();
        rt.spawn(until_stopped(node.clone(), async move {
            loop {
                let f = match files.recv().await {
                    Ok(f) => f,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => return,
                };
                let body = serde_json::json!({
                    "id": f.id, "name": f.name, "size": f.size, "sha256": f.sha256,
                });
                let m = crate::link::mqtt::Msg::new(
                    idn_mqtt::topic::LOCAL_FILE,
                    serde_json::to_vec(&body).unwrap_or_default(),
                    1,
                    false,
                );
                let b = b.clone();
                let _ = tokio::task::spawn_blocking(move || b.publish_or_hold(&m)).await;
            }
        }));
    }
    // A message no device has subscribed for yet is held here, not lost: taken, it is
    // done at the Site Manager (idn-site-manager.md §SM.6.4).
    node.set_downlink(move |it| {
        it.kind == idn_link::mqtt::KIND
            && bridge_decode(&it.payload).is_some_and(|m| {
                match blocking(|| broker.publish_or_hold(&m)) {
                    Ok(true) => {
                        // (At most one line a second: a plant's setpoints to a device away.)
                        static SAID: std::sync::Mutex<idn_open_protocol::log::Throttle> =
                            std::sync::Mutex::new(idn_open_protocol::log::Throttle::new(
                                std::time::Duration::from_secs(1),
                            ));
                        use idn_common::sync::LockOk as _;
                        SAID.lock_ok().log(
                            &format!(
                                "mqtt: {} held: no device has subscribed for it yet",
                                m.topic
                            ),
                            "held",
                        );
                        true
                    }
                    Ok(false) => true,
                    Err(_) => false,
                }
            })
    });
    Ok(format!(
        "{loopback}{}",
        cfg.listen
            .as_ref()
            .map_or(String::new(), |l| format!(" and {l} (login)"))
    ))
}

/// A loopback port to suggest for the endpoint when its address `taken` couldn't be had:
/// the Node's own (`ports::NODE_MQTT_LOOPBACK`) unless that is the one taken, else one the
/// system finds free now (the message said to take 1885 when 1885 was the port taken).
/// `None` when neither can be bound (the message then says how to set one).
pub fn other_loopback(taken: &str) -> Option<u16> {
    let taken = taken.parse::<std::net::SocketAddr>().ok().map(|a| a.port());
    // (Bound and let go at once: free now, not held for the Node.)
    let free = |p: u16| {
        std::net::TcpListener::bind(("127.0.0.1", p))
            .and_then(|l| l.local_addr())
            .ok()
            .map(|a| a.port())
    };
    let own = idn_common::ports::NODE_MQTT_LOOPBACK;
    if taken != Some(own)
        && let Some(p) = free(own)
    {
        return Some(p);
    }
    free(0).filter(|p| Some(*p) != taken)
}

#[cfg(test)]
mod tests {
    use idn_common::ports;

    /// The two default endpoints are the ports the port list names (idn-ports.md P.5).
    #[test]
    fn the_defaults_are_the_named_ports() {
        let dir = std::env::temp_dir().join(format!("idn-bridge-ports-{}", std::process::id()));
        assert_eq!(
            super::default_loopback(&dir, false),
            format!("127.0.0.1:{}", ports::MQTT)
        );
        // Beside a Site Manager of the hosting program's, whatever the Node's settings say.
        assert_eq!(
            super::default_loopback(&dir, true),
            format!("127.0.0.1:{}", ports::NODE_MQTT_LOOPBACK)
        );
        assert_eq!(
            super::BESIDE_SITE_MANAGER,
            format!("127.0.0.1:{}", ports::NODE_MQTT_LOOPBACK)
        );
    }

    /// The endpoint without a login is on the machine's own addresses only.
    #[test]
    fn the_open_endpoint_is_on_loopback_only() {
        for ok in [
            "127.0.0.1:1883",
            "127.0.0.2:1885",
            "[::1]:1883",
            "[::ffff:127.0.0.1]:1883",
            "localhost:1883",
        ] {
            assert!(super::check_loopback(ok).is_ok(), "{ok}");
        }
        for no in [
            "0.0.0.0:1883",
            "[::]:1883",
            "192.168.1.20:1883",
            "[::ffff:192.168.1.20]:1883",
            "localhost.example.org:1883",
            "plant-pc:1883",
            "localhost",
            "localhost:mqtt",
            "",
        ] {
            let e = super::check_loopback(no).expect_err(no);
            assert!(e.to_string().contains("[mqtt] loopback"), "{no}: {e}");
        }
    }

    /// The port suggested when the endpoint's is taken is another one (it said 1885 when
    /// 1885 was the one taken).
    #[test]
    fn another_port_than_the_one_taken() {
        let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let at = held.local_addr().unwrap();
        assert_ne!(super::other_loopback(&at.to_string()), Some(at.port()));
        let own = format!("127.0.0.1:{}", ports::NODE_MQTT_LOOPBACK);
        assert_ne!(super::other_loopback(&own), Some(ports::NODE_MQTT_LOOPBACK));
    }
}
