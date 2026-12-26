//! Helpers shared by integration tests.

use std::time::Duration;

/// A TCP port free on this machine now.
pub fn free_tcp() -> u16 {
    idn_common::testing::test_port()
}

/// A UDP port free on this machine now.
pub fn free_udp() -> u16 {
    idn_common::testing::test_port()
}

/// A test's own folder, removed when it is dropped (at the test's end).
pub fn dir(name: &str) -> idn_common::testing::TempDir {
    idn_common::testing::TempDir::new(&format!("link-{name}"))
}

/// Waits up to `secs` seconds for `f`; fails the test naming `what`.
pub fn wait(what: &str, secs: u64, f: impl FnMut() -> bool) {
    idn_common::testing::wait_for(what, Duration::from_secs(secs), f)
}

/// A machine's link with its state in `state_dir`, as `name`, everything else at its
/// default.
pub fn link_config(
    state_dir: impl Into<std::path::PathBuf>,
    name: &str,
) -> idn_node::link::client::LinkConfig {
    idn_node::link::client::LinkConfig {
        state_dir: state_dir.into(),
        name: name.into(),
        version: "test".into(),
        sites: None,
        settings: None,
        carrier: None,
    }
}

/// The site's HTTP routes served on `http` of this machine, with the API key `test-key`.
pub fn serve_http(
    rt: &tokio::runtime::Runtime,
    sm: &idn_site_manager::link::server::SiteManager,
    http: u16,
) {
    let router = sm.router("test-key".into());
    // Bound before anything may connect: a listener bound inside the task can come
    // after the first caller.
    let l = rt
        .block_on(tokio::net::TcpListener::bind(("127.0.0.1", http)))
        .unwrap();
    rt.spawn(async move {
        axum::serve(
            l,
            router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap();
    });
}
