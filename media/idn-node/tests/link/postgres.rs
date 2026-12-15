//! The Site Manager on an application's Postgres (idn-store.md §ST.10), run when
//! `IDN_TEST_POSTGRES` names a database to test in (`postgres://user:password@host/db`;
//! each run makes a schema of its own and drops it): a state folder that ran on redb
//! moved in at its first start (idn-store.md §ST.10.3), what it held still there, the move not done twice.

use crate::common;
use common::{dir, free_udp};

use idn_site_manager::link::server::{Config, Role, SiteManager};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

fn start(data: &Path) -> (tokio::runtime::Runtime, std::io::Result<SiteManager>) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let udp = free_udp();
    let sm = rt.block_on(SiteManager::start(Config {
        data_dir: data.to_owned(),
        quic: Some(format!("127.0.0.1:{udp}").parse().unwrap()),
        public_urls: vec![format!("idn://127.0.0.1:{udp}")],
        mqtt: None,
        stun: Vec::new(),
        ..Config::default()
    }));
    (rt, sm)
}

fn stop(rt: tokio::runtime::Runtime, sm: SiteManager) {
    drop(sm);
    rt.shutdown_timeout(Duration::from_secs(2));
}

#[test]
fn a_redb_folder_moves_into_postgres() {
    let Some(url) = idn_common::switches::value("IDN_TEST_POSTGRES") else {
        return;
    };
    let d = dir("pg-move");
    let data = d.join("sm");

    // On redb first: a user and a token.
    let (rt, sm) = start(&data);
    let sm = sm.unwrap();
    sm.set_user("sam", "password1", Some(Role::Operator))
        .unwrap();
    sm.mint_token(None, BTreeMap::new(), Duration::from_secs(600))
        .unwrap();
    assert_eq!(sm.tokens().unwrap().len(), 1);
    stop(rt, sm);
    assert!(data.join("site.redb").exists());

    // The same folder on Postgres: moved in at the start, the file renamed after.
    let schema = format!("idn_test_{}", idn_open_protocol::random::token_hex(6));
    // SAFETY: nextest runs each test in a process of its own; nothing else reads these.
    unsafe {
        std::env::set_var("IDN_STORE", &url);
        std::env::set_var("IDN_STORE_SCHEMA", &schema);
        std::env::set_var("IDN_STORE_MIGRATE", "1");
    }
    let (rt, sm) = start(&data);
    let sm = sm.unwrap();
    assert_eq!(sm.verify_user("sam", "password1"), Some(Role::Operator));
    assert_eq!(sm.tokens().unwrap().len(), 1);
    assert!(!data.join("site.redb").exists());
    assert!(data.join("site.redb.moved").exists());
    // Something new goes to Postgres, not the file.
    sm.set_user("viv", "password2", Some(Role::Viewer)).unwrap();
    stop(rt, sm);

    // Started again: not moved a second time (viv, written to Postgres only, stays).
    let (rt, sm) = start(&data);
    let sm = sm.unwrap();
    assert_eq!(sm.verify_user("viv", "password2"), Some(Role::Viewer));
    assert_eq!(sm.verify_user("sam", "password1"), Some(Role::Operator));
    stop(rt, sm);

    // Its own schema and its parts' (the broker's, beside it: idn-store.md §ST.2).
    let own = idn_store::PgConfig::new(&url, &schema).unwrap();
    for cfg in [own.clone(), own.sibling("mqtt").unwrap()] {
        let store = idn_store::Store::open(&idn_store::Backend::Postgres(cfg)).unwrap();
        store.drop_schema().unwrap();
    }
}
