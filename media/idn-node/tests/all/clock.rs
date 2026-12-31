//! The site clock through the Node (spec/extensions/idn-clock.md §C.3): the `idn-node`
//! program in user mode on test ports runs PTP, alone it becomes the master, and a
//! program connected to it gets site time; switched off, the program gets the machine's
//! own clock instead (R.30). A file of its own: the clock a program heard is per process.

use crate::common;
use common::{free_port, poll};

use idn_common::testing::TempDir;
use idn_open_protocol::node::{Node, clock};
use idn_open_protocol::xml::Element;
use std::process::{Child, Command};
use std::time::Duration;

/// A socket path short enough for `sun_path`.
fn sock(name: &str) -> String {
    let dir = std::env::var("XDG_RUNTIME_DIR")
        .ok()
        .filter(|d| !d.is_empty())
        .unwrap_or_else(|| "/tmp".into());
    format!("{dir}/iclock-{}-{name}.sock", std::process::id())
}

/// The Node process, stopped however the test ends (a failed assertion included).
struct Kill(Child, String);

impl Drop for Kill {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
        let _ = std::fs::remove_file(&self.1);
    }
}

/// Waits up to `secs` for `pred`; fails naming `what`, with the clock's last status.
#[track_caller]
fn wait_clock(secs: u64, what: &str, pred: impl Fn() -> bool) {
    poll(Duration::from_secs(secs), || {
        if pred() {
            Ok(())
        } else {
            Err(format!("{what}: {:?}", clock::status()))
        }
    });
}

/// A test's port: a thousand up in a release build, so a parallel full run's debug and
/// release clocks don't hear each other, and each test process's by its
/// own offset (as the library's PTP tests: two runs at once heard each other's clocks).
fn port(p: u16) -> u16 {
    let base = if cfg!(debug_assertions) { p } else { p + 1000 };
    base + (std::process::id() % 40) as u16 * 2
}

#[test]
fn a_lone_node_is_master_and_its_programs_get_site_time() {
    let (endpoint, state) = (sock("c"), TempDir::new("state"));
    let child = Command::new(env!("CARGO_BIN_EXE_idn-node"))
        // Test ports, which no site uses (and no master from elsewhere on them).
        .env(
            "IDN_CLOCK_PORTS",
            format!("{},{}", port(26419), port(26420)),
        )
        .args(["run", "--user", "--state"])
        .arg(state.path())
        .args([
            "--endpoint",
            &endpoint,
            "--panel-port",
            &free_port().to_string(),
        ])
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let _kill = Kill(child, endpoint.clone());
    idn_common::testing::wait_for("the Node", Duration::from_secs(10), || {
        Node::connect_to(&endpoint, "clock test").is_ok()
    });
    let node = Node::connect_to(&endpoint, "clock test").unwrap();
    assert!(
        clock::status().is_some(),
        "the clock arrives with the connection"
    );
    // Master once the announce timeout has passed with nobody else.
    wait_clock(20, "master", || clock::status().is_some_and(|c| c.usable()));
    let c = clock::status().unwrap();
    assert_eq!(c.state, "master");
    assert_eq!(
        clock::grandmaster().as_deref(),
        Some(c.grandmaster.as_str())
    );
    // A master's site time is the system's time as TAI.
    let tai = idn_common::epoch::now().as_nanos() as i128 + 37_000_000_000;
    let diff = clock::site_now().unwrap() - tai;
    assert!(
        diff.abs() < 50_000_000,
        "site time {diff} ns from the system's TAI"
    );
    // The status shows it too, with the test ports.
    let st = node.status().unwrap();
    let ce = st
        .children_named("clock")
        .next()
        .expect("clock in the status");
    assert_eq!(
        ce.attr("ports"),
        Some(format!("{}/{}", port(26419), port(26420)).as_str())
    );
    // PTP off: programs here get this machine's own clock instead (R.30 step 5), still
    // the system's time as TAI, its grandmaster the machine's.
    let r = node
        .request(Element::new("set").with_attr("clock", "off"))
        .unwrap();
    assert_eq!(r.name, "ok", "{}", r.to_xml());
    wait_clock(5, "the machine's clock", || {
        clock::status().is_some_and(|c| c.state == "machine")
    });
    let gm = clock::grandmaster().expect("a usable clock");
    assert!(gm.starts_with("machine-"), "{gm}");
    let tai = idn_common::epoch::now().as_nanos() as i128 + 37_000_000_000;
    let diff = clock::site_now().unwrap() - tai;
    assert!(
        diff.abs() < 5_000_000,
        "machine time {diff} ns from the system's TAI"
    );
}

/// The clock's protocol automatic (idn-clock.md §C.8): the Node on the Site Manager's
/// machine speaks v2 until it hears a v1 leader (Dante-compatible equipment without
/// AES67), then runs as a bridge by itself; with the equipment gone for the time set, it
/// goes back to v2.
#[test]
fn an_automatic_clock_bridges_to_v1_equipment_by_itself() {
    use idn_open_protocol::ptp::{Clock, ClockConfig, Protocol};
    let (endpoint, state) = (sock("a"), TempDir::new("auto-state"));
    // The Site Manager "here" (nothing answers there: only where it is matters), and no
    // looking for a site.
    std::fs::write(
        state.join("node.toml"),
        "name = \"AUTO-CLOCK\"\nauto_site = false\nserver = \"127.0.0.1:9\"\n",
    )
    .unwrap();
    let ports = (port(26439), port(26440));
    let child = Command::new(env!("CARGO_BIN_EXE_idn-node"))
        .env("IDN_CLOCK_PORTS", format!("{},{}", ports.0, ports.1))
        .env("IDN_CLOCK_AUTO_BACK_S", "4")
        .args(["run", "--user", "--state"])
        .arg(state.path())
        .args([
            "--endpoint",
            &endpoint,
            "--panel-port",
            &free_port().to_string(),
        ])
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let _kill = Kill(child, endpoint.clone());
    idn_common::testing::wait_for("the Node", Duration::from_secs(10), || {
        Node::connect_to(&endpoint, "auto clock test").is_ok()
    });
    let node = Node::connect_to(&endpoint, "auto clock test").unwrap();
    let clock_attrs = || {
        let st = node.status().unwrap();
        let ce = st.children_named("clock").next().expect("clock");
        let a = |k: &str| ce.attr(k).unwrap_or("").to_owned();
        (a("protocol"), a("speaks"), a("state"))
    };
    #[track_caller]
    fn until(secs: u64, what: &str, get: &dyn Fn() -> (String, String, String), want: &str) {
        poll(Duration::from_secs(secs), || {
            let got = get();
            if got.0 == "auto" && got.1 == want {
                Ok(())
            } else {
                Err(format!("{what}: {got:?}"))
            }
        });
    }
    // Alone: v2, and it leads.
    until(5, "v2 at the start", &clock_attrs, "v2");
    poll(Duration::from_secs(20), || match clock_attrs().2.as_str() {
        "master" => Ok(()),
        s => Err(format!("leading: {s}")),
    });
    // The equipment: a v1 clock that leads (as real equipment does).
    let equipment = Clock::start(ClockConfig {
        protocol: Protocol::V1,
        event_port: ports.0,
        general_port: ports.1,
        leads: true,
        ..ClockConfig::standard([0x1c, 0x4e, 0, 0, 0, 9, 0, 0], 100)
    })
    .unwrap();
    until(
        30,
        "a bridge once the v1 leader is heard",
        &clock_attrs,
        "both",
    );
    // It stays one while the equipment is there (longer than the time set).
    std::thread::sleep(Duration::from_secs(7));
    assert_eq!(clock_attrs().1, "both");
    // The equipment gone: back to v2 after the time set.
    drop(equipment);
    until(30, "v2 again", &clock_attrs, "v2");
}

/// `clock.leader`: a clock that claims a better priority isn't followed unless it is one of
/// those named, and the one named is.
#[test]
fn a_node_follows_the_leaders_it_was_told_only() {
    use idn_open_protocol::ptp::{Clock, ClockConfig};
    let (endpoint, state) = (sock("l"), TempDir::new("leader-state"));
    std::fs::write(
        state.join("node.toml"),
        "name = \"TOLD-CLOCK\"\nauto_site = false\n\
         [clock]\nprotocol = \"v2\"\nleader = \"1c-4e-00-00-00-00-00-07\"\n",
    )
    .unwrap();
    let ports = (port(27019), port(27020));
    let child = Command::new(env!("CARGO_BIN_EXE_idn-node"))
        .env("IDN_CLOCK_PORTS", format!("{},{}", ports.0, ports.1))
        .args(["run", "--user", "--state"])
        .arg(state.path())
        .args([
            "--endpoint",
            &endpoint,
            "--panel-port",
            &free_port().to_string(),
        ])
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let _kill = Kill(child, endpoint.clone());
    idn_common::testing::wait_for("the Node", Duration::from_secs(10), || {
        Node::connect_to(&endpoint, "leader test").is_ok()
    });
    let node = Node::connect_to(&endpoint, "leader test").unwrap();
    let clock_attr = |k: &str| {
        let st = node.status().unwrap();
        let ce = st.children_named("clock").next().expect("clock");
        ce.attr(k).unwrap_or("").to_owned()
    };
    // (Each leads, following nobody.)
    let leads = |n: u8, priority1: u8| {
        Clock::start(ClockConfig {
            event_port: ports.0,
            general_port: ports.1,
            leaders: Some(Vec::new()),
            ..ClockConfig::standard([0x1c, 0x4e, 0, 0, 0, 0, 0, n], priority1)
        })
        .unwrap()
    };
    let _other = leads(9, 1);
    poll(Duration::from_secs(20), || {
        match clock_attr("state").as_str() {
            "master" => Ok(()),
            s => Err(format!("leading: {s}")),
        }
    });
    // The other is heard all this time.
    std::thread::sleep(Duration::from_secs(5));
    assert_eq!(clock_attr("state"), "master");
    assert_eq!(clock_attr("leader"), "1c-4e-00-00-00-00-00-07");
    let _named = leads(7, 100);
    poll(Duration::from_secs(20), || {
        match (clock_attr("state"), clock_attr("gm")) {
            (s, gm) if s == "slave" && gm == "1c-4e-00-00-00-00-00-07" => Ok(()),
            got => Err(format!("following the one named: {got:?}")),
        }
    });
}

/// A desk that runs before its Node takes the Node's once it is given it: its outputs the
/// encryption, its inputs the routing matrix, its clock the site's. What it can't take (its
/// name offered by another program) leaves it waiting, and is taken when it is given again.
#[test]
fn a_desk_started_before_its_node_takes_its_inputs_and_the_sites_clock() {
    use idn_mixer::{Console, ConsoleConfig};
    use idn_open_protocol::node::routing::AudioReceiver;
    use std::sync::Arc;
    let desk = Console::start(ConsoleConfig {
        name: "Late FOH".into(),
        channels: 4,
        mdns: Some(false),
        secure: Some(idn_mixer::engine::waiting_config()),
        ..Default::default()
    })
    .unwrap();
    assert!(desk.waits_for_node());
    let st = desk.state();
    assert_eq!(
        (&st["waiting_for_node"], &st["routable"]),
        (&true.into(), &false.into())
    );
    assert!(desk.routing().is_err());

    let (endpoint, state) = (sock("d"), TempDir::new("late-desk-state"));
    let child = Command::new(env!("CARGO_BIN_EXE_idn-node"))
        .env(
            "IDN_CLOCK_PORTS",
            format!("{},{}", port(26219), port(26220)),
        )
        .args(["run", "--user", "--state"])
        .arg(state.path())
        .args([
            "--endpoint",
            &endpoint,
            "--panel-port",
            &free_port().to_string(),
        ])
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let _kill = Kill(child, endpoint.clone());
    idn_common::testing::wait_for("the Node", Duration::from_secs(10), || {
        Node::connect_to(&endpoint, "late desk test").is_ok()
    });
    let other = Node::connect_to(&endpoint, "another program").unwrap();
    let same_name = AudioReceiver::register(&other, "Late FOH", 2, &[]).unwrap();
    let node = Arc::new(Node::connect_to(&endpoint, "mixer").unwrap());
    desk.take_node(node.clone())
        .expect_err("its receiver's name is another program's");
    let st = desk.state();
    assert_eq!(
        (&st["waiting_for_node"], &st["routable"]),
        (&false.into(), &false.into())
    );
    assert!(desk.waits_for_node());
    drop(same_name);
    poll(Duration::from_secs(10), || {
        desk.take_node(node.clone()).map_err(|e| e.to_string())
    });
    assert!(!desk.waits_for_node());
    assert_eq!(desk.state()["routable"], true);

    // A route onto its input 3: that channel goes on the desk, the others stay off it.
    desk.command(
        "route",
        &serde_json::json!({"receiver": "Late FOH",
            "changes": [{"ch": 2, "tx": "127.0.0.1:5999", "tx_ch": 1}]}),
    )
    .unwrap();
    poll(Duration::from_secs(20), || {
        let s = desk.settings();
        let shown: Vec<Option<bool>> = s.channels.iter().map(|c| c.shown).collect();
        if shown == [None, None, Some(true), None] {
            Ok(())
        } else {
            Err(format!("placed: {shown:?}"))
        }
    });
    // Its clock follows the site's once the Node leads.
    poll(Duration::from_secs(30), || {
        let c = desk.state()["clock"].clone();
        if c["source"] == "site" {
            Ok(())
        } else {
            Err(format!("the desk's clock: {c}; {:?}", clock::status()))
        }
    });
}
