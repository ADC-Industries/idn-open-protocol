//! The Site Manager on an application's Postgres (idn-store.md §ST.10), run when
//! `IDN_TEST_POSTGRES` names a database to test in (`postgres://user:password@host/db`;
//! each run makes a schema of its own and drops it): a state folder that ran on redb
//! moved in at its first start (idn-store.md §ST.10.3), what it held still there, the move not done twice.

use crate::common;
use common::{dir, free_udp};

use idn_site_manager::link::server::{Config, Door, Listen, OffSite, Role, SiteManager, StoreAt};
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
        door: Door::Own(format!("127.0.0.1:{udp}").parse().unwrap()),
        listen: Listen {
            public_urls: vec![format!("idn://127.0.0.1:{udp}")],
            ..Listen::default()
        },
        off_site: OffSite {
            stun: Vec::new(),
            ..OffSite::default()
        },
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
    let Some(url) = idn_common::testing::need_value("postgres", "IDN_TEST_POSTGRES") else {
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

/// Two Site Managers in one process, each with a store the program names
/// (`Config::store.at`) and none in the environment: each in its own schema, what one
/// holds unseen by the other, and still there after a restart.
#[test]
fn two_in_one_process_each_have_their_own_named_store() {
    let Some(url) = idn_common::testing::need_value("postgres", "IDN_TEST_POSTGRES") else {
        return;
    };
    let d = dir("pg-named");
    let named = |name: &str| {
        let schema = format!("idn_test_{}", idn_open_protocol::random::token_hex(6));
        let cfg = idn_store::PgConfig::new(&url, &schema)
            .unwrap()
            .migrate(true);
        (d.join(name), cfg)
    };
    let start = |data: &Path, cfg: &idn_store::PgConfig| {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let udp = free_udp();
        let sm = rt
            .block_on(SiteManager::start(Config {
                data_dir: data.to_owned(),
                door: Door::Own(format!("127.0.0.1:{udp}").parse().unwrap()),
                listen: Listen {
                    public_urls: vec![format!("idn://127.0.0.1:{udp}")],
                    ..Listen::default()
                },
                off_site: OffSite {
                    stun: Vec::new(),
                    ..OffSite::default()
                },
                store: StoreAt {
                    at: Some(idn_store::Backend::Postgres(cfg.clone())),
                    ..StoreAt::default()
                },
                ..Config::default()
            }))
            .unwrap();
        (rt, sm)
    };
    let (a_dir, a_cfg) = named("a");
    let (b_dir, b_cfg) = named("b");
    let (a_rt, a) = start(&a_dir, &a_cfg);
    let (b_rt, b) = start(&b_dir, &b_cfg);
    a.set_user("ann", "password1", Some(Role::Operator))
        .unwrap();
    a.mint_token(None, BTreeMap::new(), Duration::from_secs(600))
        .unwrap();
    b.set_user("bob", "password2", Some(Role::Viewer)).unwrap();
    assert_eq!(a.tokens().unwrap().len(), 1);
    assert_eq!(b.tokens().unwrap().len(), 0);
    assert_eq!(b.verify_user("ann", "password1"), None);
    assert_eq!(a.verify_user("bob", "password2"), None);
    // Neither kept a database file: the state is in Postgres.
    assert!(!a_dir.join("site.redb").exists());
    assert!(!b_dir.join("site.redb").exists());
    stop(a_rt, a);

    // One started again while the other runs on: what it held is still there.
    let (a_rt, a) = start(&a_dir, &a_cfg);
    assert_eq!(a.verify_user("ann", "password1"), Some(Role::Operator));
    assert_eq!(a.tokens().unwrap().len(), 1);
    assert_eq!(b.verify_user("bob", "password2"), Some(Role::Viewer));
    stop(a_rt, a);
    stop(b_rt, b);

    for cfg in [a_cfg, b_cfg] {
        for cfg in [cfg.clone(), cfg.sibling("mqtt").unwrap()] {
            let store = idn_store::Store::open(&idn_store::Backend::Postgres(cfg)).unwrap();
            store.drop_schema().unwrap();
        }
    }
}
