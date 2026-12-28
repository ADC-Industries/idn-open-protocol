//! The test site as a test uses it: one site with a Node and the library, checked and
//! dropped; sites side by side, and started at the same moment, with nothing shared.

use idn_test_site::TestSite;
use std::path::PathBuf;

#[test]
fn a_site_with_a_node_and_the_library_is_ready_and_leaves_nothing() {
    let site = TestSite::builder("ready")
        .nodes(1)
        .library(true)
        .library_file("Sunday/Welcome.mp4", b"welcome".to_vec())
        .start()
        .expect("the test site starts");
    let root = site.dir().to_owned();
    assert!(root.is_dir());
    // The Node: in this site, connected, listed online; a program on its machine reaches it.
    let node = site.node(0);
    let status = node.handle().site_status();
    assert_eq!(status.state, "enrolled", "{status:?}");
    assert!(status.connected, "{status:?}");
    assert_eq!(
        status.server.as_deref(),
        Some(site.discovery_address().as_str())
    );
    assert!(
        site.authority()
            .devices()
            .iter()
            .any(|d| d.fingerprint == node.fingerprint() && d.online && !d.revoked)
    );
    let program = node
        .connect("test-site-check")
        .expect("its endpoint answers");
    assert!(program.status().is_ok());
    drop(program);
    // The HTTPS API answers on its port.
    let (api, cert) = site.https_api().expect("the HTTPS API runs");
    assert!(!cert.is_empty());
    assert!(std::net::TcpStream::connect(api).is_ok());
    assert!(site.admin_password().is_some_and(|p| p.len() >= 16));
    // Tokens: the administrator's for the Site Manager's own API, and one for an engine on
    // the Node, which the Node takes.
    let admin = site.admin_token().expect("an administrator's token");
    let checked = site
        .site_manager()
        .verify_token(&admin, "site-manager")
        .expect("the Site Manager takes it");
    assert_eq!(checked.role, idn_site_manager::users::Role::Admin);
    let desk = site
        .token("desk", Some(node.fingerprint()), "control")
        .expect("an engine's token");
    let claims = node
        .handle()
        .token_check("desk")
        .check(&desk)
        .expect("the Node takes it");
    assert_eq!(
        claims.scope,
        idn_open_protocol::trust::token::Scope::Control
    );
    assert_eq!(claims.machine, node.fingerprint());
    // The library: found over the site, its file listed.
    let library = site.library().expect("the library answers");
    let catalog = library.catalog().expect("its catalog");
    assert!(
        catalog.items.iter().any(|i| i.path == "Sunday/Welcome.mp4"),
        "{} items",
        catalog.items.len()
    );
    drop(library);
    // A membership of the test's own, as a program on a site machine has.
    let me = site.member("Test program").expect("a membership");
    assert!(me.creds().is_some());
    // Dropped: everything stopped, the folder gone.
    drop(site);
    assert!(!root.exists(), "{} left behind", root.display());
}

#[test]
fn sites_side_by_side_share_no_port_folder_or_machine() {
    let a = TestSite::start("side-a").expect("site A starts");
    let b = TestSite::start("side-b").expect("site B starts");
    assert!(!a.dir().starts_with(b.dir()) && !b.dir().starts_with(a.dir()));
    assert_ne!(a.discovery_address(), b.discovery_address());
    let (api_a, cert_a) = a.https_api().expect("A's API");
    let (api_b, cert_b) = b.https_api().expect("B's API");
    assert_ne!(api_a, api_b);
    assert_ne!(cert_a, cert_b);
    assert_ne!(a.node(0).endpoint(), b.node(0).endpoint());
    assert_ne!(a.node(0).fingerprint(), b.node(0).fingerprint());
    assert_ne!(a.authority().site_id(), b.authority().site_id());
    // Each Node is in its own site only, and each library answers in its own.
    for (site, other) in [(&a, &b), (&b, &a)] {
        let listed: Vec<String> = site
            .authority()
            .devices()
            .into_iter()
            .map(|d| d.fingerprint)
            .collect();
        assert!(listed.iter().any(|f| f == site.node(0).fingerprint()));
        assert!(!listed.iter().any(|f| f == other.node(0).fingerprint()));
        assert_eq!(
            site.node(0).handle().site_status().server.as_deref(),
            Some(site.discovery_address().as_str())
        );
        let library = site.library().expect("its library");
        assert!(library.catalog().is_ok());
    }
    // Two more started at the same moment on two threads, beside these.
    let started: Vec<(PathBuf, String)> = std::thread::scope(|s| {
        let starting: Vec<_> = ["side-c", "side-d"]
            .into_iter()
            .map(|name| {
                s.spawn(move || {
                    let site = TestSite::builder(name)
                        .nodes(2)
                        .library(false)
                        .start()
                        .expect("a site starts beside the others");
                    for n in site.nodes() {
                        assert_eq!(n.handle().site_status().state, "enrolled");
                    }
                    assert!(site.library().is_err(), "none asked for");
                    (site.dir().to_owned(), site.discovery_address())
                })
            })
            .collect();
        starting
            .into_iter()
            .map(|h| h.join().expect("no panic"))
            .collect()
    });
    assert_ne!(started[0].0, started[1].0);
    assert_ne!(started[0].1, started[1].1);
    for (dir, _) in &started {
        assert!(!dir.exists(), "{} left behind", dir.display());
    }
    let (dir_a, dir_b) = (a.dir().to_owned(), b.dir().to_owned());
    a.stop().expect("A stops cleanly");
    b.stop().expect("B stops cleanly");
    assert!(!dir_a.exists() && !dir_b.exists());
}

/// A desk that runs before its Node takes the site's tokens once it is given the Node: the
/// same check its front was made with refuses them before.
#[test]
fn a_desk_started_before_its_node_takes_the_sites_tokens() {
    use idn_mixer::{Console, ConsoleConfig};
    use std::time::Duration;
    let site = TestSite::builder("late-desk")
        .nodes(1)
        .library(false)
        .start()
        .expect("the test site starts");
    let node = site.node(0);
    let desk = Console::start(ConsoleConfig {
        name: "Late tokens".into(),
        channels: 4,
        mdns: Some(false),
        secure: Some(idn_mixer::engine::waiting_config()),
        ..Default::default()
    })
    .expect("the desk starts");
    let token = site
        .token("desk", Some(node.fingerprint()), "control")
        .expect("a desk's token");
    let check = desk.token_check().expect("a check from the start");
    assert!(!check.available());
    check.check(&token).expect_err("no site yet");
    let program = node.connect("late desk").expect("its endpoint answers");
    desk.take_node(std::sync::Arc::new(program))
        .expect("the desk takes its Node");
    idn_common::testing::wait_for("the token taken", Duration::from_secs(10), || {
        check.check(&token).is_ok()
    });
    assert!(!desk.waits_for_node());
    drop((desk, check));
    site.stop().expect("the site stops cleanly");
}
