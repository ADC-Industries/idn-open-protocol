//! Joins: what a machine is answered, which name it keeps, and what a join that comes to
//! nothing leaves behind.

use super::super::tests::{join, join_as, started};
use super::*;
use idn_common::code::code_of;

/// A machine keeps the name it joined by: another token doesn't rename it, nor does the
/// default name it offers; a name set on it does. Its topic stays as made.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_token_doesnt_rename_a_known_machine() {
    let d = idn_common::testing::TempDir::new("idn-sm-join-names");
    let sm = started(d.path()).await;
    let token = |name: Option<&str>| {
        let hour = Duration::from_secs(3600);
        let name = name.map(str::to_owned);
        let (text, _) = sm.mint_token(name, BTreeMap::new(), hour).unwrap();
        Token::decode(&text).unwrap()
    };
    let mk = idn_open_protocol::trust::pki::KeyFile::generate().unwrap();
    let fp = idn_open_protocol::trust::pki::key_fingerprint(&mk.spki());
    let joined = async |t: Token, name: &str, default: bool| {
        sm.redeem(&join_as(&sm, &t, &mk, name, default)).unwrap();
        let m = sm.machine(&fp).expect("its record");
        (m.name, m.topic)
    };
    let (name, topic) = joined(token(Some("Stage")), "HOST-1", true).await;
    assert_eq!(name, "Stage");
    for t in [Some("Balcony"), None] {
        let again = joined(token(t), "HOST-1", true).await;
        assert_eq!(again, ("Stage".to_owned(), topic.clone()), "{t:?}");
    }
    let named = joined(token(Some("Balcony")), "Front desk", false).await;
    assert_eq!(named, ("Front desk".to_owned(), topic));
    sm.shutdown().await;
}

/// The answer says whether the name is the site's own for the machine: its token's, or
/// the one it knew the machine by; not the one the machine offered, come back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_join_says_whether_the_site_gave_the_name() {
    let d = idn_common::testing::TempDir::new("idn-sm-join-given");
    let sm = started(d.path()).await;
    let token = |name: Option<&str>| {
        let hour = Duration::from_secs(3600);
        let name = name.map(str::to_owned);
        let (text, _) = sm.mint_token(name, BTreeMap::new(), hour).unwrap();
        Token::decode(&text).unwrap()
    };
    let key = || idn_open_protocol::trust::pki::KeyFile::generate().unwrap();
    let said = async |mk: &idn_open_protocol::trust::pki::KeyFile,
                      t: Option<&str>,
                      name: &str,
                      default: bool| {
        let a = sm
            .redeem(&join_as(&sm, &token(t), mk, name, default))
            .unwrap();
        let a: serde_json::Value = serde_json::from_slice(&a).unwrap();
        (
            a["name"].as_str().unwrap().to_owned(),
            a["name_given"].clone(),
        )
    };
    // No name on the token: the machine's default comes back, not given; again so at
    // a second join.
    let plain = key();
    for _ in 0..2 {
        let a = said(&plain, None, "HOST-1", true).await;
        assert_eq!(a, ("HOST-1".to_owned(), false.into()));
    }
    // The token's name is the site's; so is the one the site knows the machine by.
    let named = key();
    let a = said(&named, Some("Stage"), "HOST-2", true).await;
    assert_eq!(a, ("Stage".to_owned(), true.into()));
    let a = said(&named, None, "HOST-2", true).await;
    assert_eq!(a, ("Stage".to_owned(), true.into()));
    // A name set on the machine is its own.
    let a = said(&key(), Some("Balcony"), "Front desk", false).await;
    assert_eq!(a, ("Front desk".to_owned(), false.into()));
    sm.shutdown().await;
}

/// Why a join is refused has its code: a token taken back is remembered as such until
/// it would have run out, and is gone from every list at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_join_says_why() {
    let d = idn_common::testing::TempDir::new("idn-sm-join-codes");
    let sm = started(d.path()).await;
    let mint = |ttl| {
        let (text, _) = sm.mint_token(None, BTreeMap::new(), ttl).unwrap();
        Token::decode(&text).unwrap()
    };
    let hour = Duration::from_secs(3600);
    let mk = idn_open_protocol::trust::pki::KeyFile::generate().unwrap();
    let other = idn_open_protocol::trust::pki::KeyFile::generate().unwrap();
    let why = async |it: Item| code_of(&sm.redeem(&it).unwrap_err());

    let gone = mint(hour);
    assert!(sm.revoke_token(&gone.id_hex()).unwrap());
    assert!(!sm.revoke_token(&gone.id_hex()).unwrap(), "once");
    assert!(sm.tokens().unwrap().is_empty());
    assert_eq!(why(join(&sm, &gone, &mk)).await, Code::CodeRevoked);

    let mut never = mint(hour);
    never.id = [7; 8];
    assert_eq!(why(join(&sm, &never, &mk)).await, Code::NotFound);

    let late = mint(Duration::from_millis(1));
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(why(join(&sm, &late, &mk)).await, Code::CodeExpired);
    // (One past its time has nothing to remember.)
    assert!(sm.revoke_token(&late.id_hex()).unwrap());
    assert_eq!(why(join(&sm, &late, &mk)).await, Code::NotFound);

    let once = mint(hour);
    let mut forged = mint(hour);
    forged.id = once.id;
    assert_eq!(why(join(&sm, &forged, &mk)).await, Code::CodeWrong);
    sm.redeem(&join(&sm, &once, &mk)).unwrap();
    assert_eq!(why(join(&sm, &once, &other)).await, Code::CodeUsed);
    sm.shutdown().await;
}

/// A join with a made-up token, or without the token's proof, is refused at once while
/// others are being enrolled: it doesn't wait where they do, nor hold them up.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_made_up_token_waits_for_nobody() {
    let d = idn_common::testing::TempDir::new("idn-sm-join-made-up");
    let sm = started(d.path()).await;
    let hour = Duration::from_secs(3600);
    let mint = || {
        let (text, _) = sm.mint_token(None, BTreeMap::new(), hour).unwrap();
        Token::decode(&text).unwrap()
    };
    let mk = idn_open_protocol::trust::pki::KeyFile::generate().unwrap();
    let (mut made_up, real, mut forged) = (mint(), mint(), mint());
    made_up.id = [7; 8];
    forged.id = real.id;
    let asks = [
        (join(&sm, &made_up, &mk), Code::NotFound),
        (join(&sm, &forged, &mk), Code::CodeWrong),
    ];
    // (An enrolment under way.)
    let (locked, is) = std::sync::mpsc::channel();
    let (done, over) = std::sync::mpsc::channel::<()>();
    let me = sm.clone();
    let enrolling = std::thread::spawn(move || {
        let _one = me.0.new_records.lock_ok();
        locked.send(()).unwrap();
        let _ = over.recv();
    });
    is.recv().unwrap();
    for (it, code) in asks {
        let me = sm.clone();
        let asked = tokio::task::spawn_blocking(move || me.redeem(&it));
        let r = tokio::time::timeout(Duration::from_secs(10), asked).await;
        if r.is_err() {
            let _ = done.send(());
        }
        let e = r.expect("at once").unwrap().unwrap_err();
        assert_eq!(code_of(&e), code);
    }
    done.send(()).unwrap();
    enrolling.join().unwrap();
    sm.redeem(&join(&sm, &real, &mk)).unwrap();
    sm.shutdown().await;
}

/// Joins have places of their own: with none left one more is told so at once, and
/// counted; one that never asks is given up after a while.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn joins_have_places_of_their_own() {
    let d = idn_common::testing::TempDir::new("idn-sm-join-places");
    let sm = SiteManager::start(Config {
        data_dir: d.path().to_owned(),
        door: Door::Own("127.0.0.1:0".parse().unwrap()),
        off_site: OffSite {
            stun: Vec::new(),
            ..Default::default()
        },
        ..Default::default()
    })
    .await
    .unwrap();
    let door = sm.0.door.lock_ok().clone().expect("its door");
    let at = door.local_addr().unwrap().to_string();
    let ca: [u8; 32] = idn_common::hex::unhex(&sm.ca_fingerprint())
        .unwrap()
        .try_into()
        .unwrap();
    let connect = || async {
        let tls = idn_link::tls::join_config(ca, Arc::default()).unwrap();
        transport::connect_quic(&at, tls, &idn_link::tls::site_name(&ca)).await
    };
    let own = || {
        sm.0.joins
            .take(idn_web::shares::from_remote("127.0.0.1:1"))
            .expect("a place")
    };
    let mut held: Vec<_> = (0..JOINS).map(|_| own()).collect();
    // (Told as it connects, or right after.)
    let busy = match connect().await {
        Err(e) => e,
        Ok(link) => tokio::time::timeout(Duration::from_secs(10), link.accept())
            .await
            .expect("closed at once")
            .err()
            .expect("no room"),
    };
    let as_busy = idn_link::busy::classify(&busy);
    assert_eq!(as_busy, idn_link::busy::Attempt::Busy, "{busy}");
    assert_eq!(sm.0.joins.refused(), 1);
    // A place free: it is taken by the next, which says nothing, and free again after.
    held.pop();
    let silent = connect().await.expect("room for it");
    let t = tokio::time::Instant::now();
    while sm.0.joins.held() < JOINS {
        assert!(t.elapsed() < Duration::from_secs(10), "it takes a place");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let ended = tokio::time::timeout(JOIN_WITHIN + Duration::from_secs(10), silent.closed());
    ended.await.expect("ended");
    drop(held);
    sm.shutdown().await;
}

/// A machine whose answer was lost asks again with its token, past the token's time too,
/// until it has linked; no other machine can, nor it once it was removed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_answer_is_given_again_until_the_machine_links() {
    let d = idn_common::testing::TempDir::new("idn-sm-join-again");
    let sm = started(d.path()).await;
    let key = || idn_open_protocol::trust::pki::KeyFile::generate().unwrap();
    let fp = |k: &idn_open_protocol::trust::pki::KeyFile| {
        idn_open_protocol::trust::pki::key_fingerprint(&k.spki())
    };
    let used = |it: Item| code_of(&sm.redeem(&it).unwrap_err()) == Code::CodeUsed;
    let has_cert = |a: Vec<u8>| {
        let a: serde_json::Value = serde_json::from_slice(&a).unwrap();
        a["cert"].is_string()
    };
    let mint = |waiting: bool| {
        let hour = Duration::from_secs(3600);
        let (text, rec) = sm.mint(None, BTreeMap::new(), hour, waiting).unwrap();
        (Token::decode(&text).unwrap(), rec.id)
    };
    // Its time run out meanwhile.
    let run_out = |id: &str| {
        sm.0.store
            .write(|w| {
                let b = w.get(TOKENS, id)?.expect("the token");
                let mut t: TokenRecord = serde_json::from_slice(&b).unwrap();
                t.expires_ms = wire::now_ms() - 1000;
                w.insert(TOKENS, id, serde_json::to_vec(&t).unwrap().as_slice())
            })
            .unwrap()
    };
    let (mk, other) = (key(), key());
    let (plain, id) = mint(false);
    sm.redeem(&join(&sm, &plain, &mk)).unwrap();
    run_out(&id);
    assert!(has_cert(sm.redeem(&join(&sm, &plain, &mk)).unwrap()));
    assert!(used(join(&sm, &plain, &other)));
    assert_eq!(sm.machines().unwrap().len(), 1);
    sm.token_done(&fp(&mk));
    assert!(used(join(&sm, &plain, &mk)), "it has linked");
    // The same with one that had to be admitted.
    let (waits, id) = mint(true);
    assert!(!has_cert(sm.redeem(&join(&sm, &waits, &other)).unwrap()));
    assert!(sm.admit_waiting(&id).unwrap());
    for _ in 0..2 {
        assert!(has_cert(sm.redeem(&join(&sm, &waits, &other)).unwrap()));
    }
    assert!(used(join(&sm, &waits, &mk)));
    sm.token_done(&fp(&other));
    assert!(used(join(&sm, &waits, &other)));
    // Removed before it ever linked.
    let (third, gone) = (mint(false).0, key());
    sm.redeem(&join(&sm, &third, &gone)).unwrap();
    sm.revoke(&fp(&gone)).unwrap();
    assert!(used(join(&sm, &third, &gone)));
    // Each join told once.
    sm.shutdown().await;
    let joined = sm.journal_after(0, 100).unwrap();
    let joined = joined.iter().filter(|e| e["event"] == "joined").count();
    assert_eq!(joined, 3);
}

/// Only the site's own answers end a machine's asking; a failure here doesn't.
#[test]
fn a_failure_is_no_refusal() {
    assert!(join_refused(&Code::CodeUsed.io("used")));
    assert!(join_refused(&Code::CodeRevoked.io("revoked")));
    assert!(!join_refused(&io::Error::other("the database is away")));
    assert!(!join_refused(&io::ErrorKind::TimedOut.into()));
    assert!(!join_refused(&io::Error::from_raw_os_error(28)));
}

/// A join the site CA refuses after its token was taken leaves everything as it was: the
/// token is unused, for another machine to join with, and a revoked machine stays on the
/// revoked list.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_join_that_fails_changes_nothing() {
    let d = idn_common::testing::TempDir::new("idn-sm-join-undone");
    let sm = started(d.path()).await;
    let mint = || {
        let (text, _) = sm
            .mint_token(None, BTreeMap::new(), Duration::from_secs(3600))
            .unwrap();
        Token::decode(&text).unwrap()
    };
    let mk = idn_open_protocol::trust::pki::KeyFile::generate().unwrap();
    let fp = idn_open_protocol::trust::pki::key_fingerprint(&mk.spki());
    sm.redeem(&join(&sm, &mint(), &mk)).unwrap();
    sm.revoke(&fp).unwrap();
    let revoked = || {
        let list = sm.revocations().unwrap();
        list.iter().filter(|r| r["fingerprint"] == *fp).count()
    };
    assert_eq!(revoked(), 1);

    let token = mint();
    assert!(sm.redeem(&join(&sm, &token, &mk)).is_err());
    let kept = sm.tokens().unwrap();
    let kept = kept.iter().find(|t| t.id == token.id_hex()).unwrap();
    assert_eq!(kept.used_by, None);
    assert!(!kept.unlinked);
    assert_eq!(revoked(), 1, "still on the revoked list");
    assert!(sm.machine(&fp).is_some_and(|m| m.revoked));
    // The same token enrols another machine.
    let other = idn_open_protocol::trust::pki::KeyFile::generate().unwrap();
    sm.redeem(&join(&sm, &token, &other)).unwrap();
    sm.shutdown().await;
}
