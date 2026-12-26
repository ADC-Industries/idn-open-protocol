//! A feed end to end (R.22): a CSV file read by IDN Data, its rows received from the
//! feed's text-only source, a change to the file seen by the receiver, kept in
//! feeds.json for the next start.

use idn_data::{Feed, Feeds};
use idn_open_protocol::api::{Publisher, PublisherConfig};
use idn_open_protocol::input::InputConfig;
use idn_open_protocol::link::LinkConfig;
use idn_open_protocol::text::TextReceiver;
use serde_json::json;
use std::time::{Duration, Instant};

#[test]
fn a_file_feed_reaches_a_receiver_and_follows_changes() {
    let dir = std::env::temp_dir().join(format!("idn-data-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let csv = dir.join("scores.csv");
    std::fs::write(&csv, "Team,Score\nLions,3\nBears,1\n").unwrap();
    let publisher = || {
        Publisher::new(PublisherConfig {
            mdns: Some(false),
            link: Some(LinkConfig::ephemeral()),
            ..Default::default()
        })
        .unwrap()
    };
    let feeds = Feeds::start(publisher(), Some(dir.join("state"))).unwrap();
    feeds
        .add(
            Feed::from_json(&json!({"name": "Scores", "from": csv.to_str().unwrap(), "every": 5}))
                .unwrap(),
        )
        .unwrap();
    // The feed's source, by its port (no discovery here).
    let port = |feeds: &Feeds| {
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            let s = feeds.state();
            if s["feeds"][0]["rows"].is_number() || Instant::now() > end {
                let name = s["feeds"][0]["source"].as_str().unwrap().to_owned();
                assert!(name.ends_with("(Data: Scores)"), "{name}");
                return s;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    let s = port(&feeds);
    assert_eq!(s["feeds"][0]["rows"], 2, "{s}");
    // In the file's order.
    assert_eq!(s["feeds"][0]["columns"], json!(["Team", "Score"]));
    let rx = TextReceiver::open(
        &format!("127.0.0.1:{}", feeds_port(&feeds)),
        InputConfig {
            link: Some(LinkConfig::ephemeral()),
            ..InputConfig::new("")
        },
    )
    .unwrap();
    let wait = |pred: &dyn Fn(&idn_open_protocol::text::DataMessage) -> bool| {
        let end = Instant::now() + Duration::from_secs(15);
        while Instant::now() < end {
            if let Some(m) = rx.data(Duration::from_millis(200))
                && pred(&m)
            {
                return Some(m);
            }
        }
        None
    };
    let m = wait(&|m| m.rows.len() == 2).expect("the rows (by the repeat)");
    assert_eq!(m.rows[0]["Team"], "Lions");
    // The sheet changes: read again (now), and the receiver has it.
    std::fs::write(&csv, "Team,Score\nLions,4\nBears,1\nTigers,0\n").unwrap();
    feeds.read_now("Scores").unwrap();
    let m = wait(&|m| m.rows.len() == 3).expect("the new rows");
    assert_eq!(m.rows[0]["Score"], "4");
    // The file goes: the last rows stay, with why.
    std::fs::remove_file(&csv).unwrap();
    feeds.read_now("Scores").unwrap();
    let m = wait(&|m| m.error.is_some()).expect("the error");
    assert_eq!(m.rows.len(), 3);
    // Kept for the next start.
    drop(rx);
    drop(feeds);
    let again = Feeds::start(publisher(), Some(dir.join("state"))).unwrap();
    assert_eq!(again.state()["feeds"][0]["name"], "Scores");
    // Its last good rows too (written after the feeds' lock let go).
    assert_eq!(again.state()["feeds"][0]["rows"], 3);
    drop(again);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A feed's address with a key in it, refused by its server: the error every receiver gets,
/// and the state's, say why and from which host, never the key.
#[test]
fn a_refused_feeds_error_reaches_receivers_without_its_key() {
    use std::io::{Read, Write};
    // (The server here is this machine's own.)
    idn_data::LOCAL_FEEDS.store(true, std::sync::atomic::Ordering::Relaxed);
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let at = l.local_addr().unwrap();
    std::thread::spawn(move || {
        for c in l.incoming() {
            let Ok(mut c) = c else { break };
            let mut b = [0u8; 1024];
            let _ = c.read(&mut b);
            let _ = write!(c, "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n");
        }
    });
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        link: Some(LinkConfig::ephemeral()),
        ..Default::default()
    })
    .unwrap();
    let feeds = Feeds::start(publisher, None).unwrap();
    let from = format!("http://{at}/scores.csv?key=SECRET");
    feeds
        .add(Feed::from_json(&json!({"name": "Scores", "from": from, "every": 5})).unwrap())
        .unwrap();
    let rx = TextReceiver::open(
        &format!("127.0.0.1:{}", feeds_port(&feeds)),
        InputConfig {
            link: Some(LinkConfig::ephemeral()),
            ..InputConfig::new("")
        },
    )
    .unwrap();
    let end = Instant::now() + Duration::from_secs(15);
    let error = loop {
        assert!(Instant::now() < end, "no error came");
        if let Some(e) = rx.data(Duration::from_millis(200)).and_then(|m| m.error) {
            break e;
        }
    };
    assert!(error.contains("403"), "{error}");
    assert!(error.contains("127.0.0.1"), "{error}");
    assert!(!error.contains("SECRET"), "{error}");
    assert_eq!(feeds.state()["feeds"][0]["error"], json!(error));
}

/// A feed changed while its old address is still being read: the late answer isn't taken for
/// the new address's, which is read next; and a feed renamed goes by its new name.
#[test]
fn a_feed_changed_while_it_is_read_is_read_again() {
    use idn_common::testing::wait_for;
    use std::io::{Read, Write};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, mpsc};
    // (The server here is this machine's own.)
    idn_data::LOCAL_FEEDS.store(true, Ordering::Relaxed);
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let at = l.local_addr().unwrap();
    let asked = Arc::new(AtomicBool::new(false));
    let (go, held) = mpsc::channel::<()>();
    let held = Arc::new(Mutex::new(held));
    let seen = asked.clone();
    std::thread::spawn(move || {
        for c in l.incoming() {
            let Ok(mut c) = c else { break };
            let (seen, held) = (seen.clone(), held.clone());
            std::thread::spawn(move || {
                let mut b = [0u8; 1024];
                let n = c.read(&mut b).unwrap_or(0);
                let old = b[..n].starts_with(b"GET /old");
                if old {
                    seen.store(true, Ordering::Relaxed);
                    let _ = held.lock().unwrap().recv_timeout(Duration::from_secs(20));
                }
                let body = if old { "Title\nold\n" } else { "Title\nnew\n" };
                let _ = write!(
                    c,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/csv\r\nContent-Length: {}\r\n\
                     Connection: close\r\n\r\n{body}",
                    body.len()
                );
            });
        }
    });
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        link: Some(LinkConfig::ephemeral()),
        ..Default::default()
    })
    .unwrap();
    let feeds = Feeds::start(publisher, None).unwrap();
    let feed = |name: &str, path: &str| {
        let from = format!("http://{at}/{path}.csv");
        Feed::from_json(&json!({"name": name, "from": from, "every": 3600})).unwrap()
    };
    feeds.add(feed("Scores", "old")).unwrap();
    wait_for("the old address read", Duration::from_secs(10), || {
        asked.load(Ordering::Relaxed)
    });
    feeds.set("Scores", feed("Scores", "new")).unwrap();
    go.send(()).unwrap();
    let title = |feeds: &Feeds| feeds.state()["feeds"][0]["sample"][0]["Title"].clone();
    wait_for("the new address read", Duration::from_secs(10), || {
        let now = title(&feeds);
        assert_ne!(now, "old");
        now == "new"
    });

    feeds.add(feed("Other", "new")).unwrap();
    assert!(feeds.set("Scores", feed("Other", "new")).is_err());
    assert!(feeds.set("None", feed("None", "new")).is_err());
    feeds.set("Scores", feed("Goals", "new")).unwrap();
    let s = feeds.state();
    assert_eq!(s["feeds"][0]["name"], "Goals");
    let source = s["feeds"][0]["source"].as_str().unwrap();
    assert!(source.ends_with("(Data: Goals)"), "{source}");
    wait_for("the renamed feed read", Duration::from_secs(10), || {
        title(&feeds) == "new"
    });
}

fn feeds_port(feeds: &Feeds) -> u16 {
    feeds.state()["feeds"][0]["port"].as_u64().unwrap() as u16
}
