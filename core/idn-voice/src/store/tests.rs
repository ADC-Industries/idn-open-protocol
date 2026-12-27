//! The store's tests, and what the files of them share.

use super::*;
use crate::model::{Access, Channel, Handset, Kind};

mod recordings;
mod writing;

fn dir(name: &str) -> idn_common::testing::TempDir {
    idn_common::testing::TempDir::new(&format!("voice-store-{name}"))
}

/// Messages and transmissions written by the writer thread are there after a restart,
/// and their numbers go on from where they were.
#[test]
fn numbers_go_on_after_a_restart() {
    let d = dir("restart");
    let t = |id| Transmission {
        id,
        channel: Some(1),
        to: Vec::new(),
        from: "a".into(),
        start_ms: 1,
        end_ms: 2,
        frames: 3,
        handset: None,
        from_id: None,
        object: None,
        object_bytes: None,
        ..Default::default()
    };
    {
        let s = Store::open(&d, None).unwrap();
        for i in 0..5 {
            s.add_message("c:1", "a", &format!("m{i}"), i).unwrap();
        }
        let id = s.next_transmission().unwrap();
        s.put_transmission(&t(id)).unwrap();
        assert_eq!(s.history("c:1", 10).unwrap().len(), 5);
    }
    let s = Store::open(&d, None).unwrap();
    let m = s.add_message("c:1", "a", "after", 9).unwrap();
    assert_eq!(m.seq, 6);
    assert_eq!(s.next_transmission().unwrap(), 2);
    assert!(s.transmission(1).unwrap().is_some());
    let h = s.history("c:1", 10).unwrap();
    assert_eq!(h.len(), 6);
    assert_eq!(h.last().unwrap().text, "after");
    drop(s);
}

/// The tables copied into a backup or moved to another store are every one a store has: a
/// table left out of the list was lost with neither saying so.
#[test]
fn every_table_is_in_the_list_copied() {
    let d = dir("tables");
    let s = Store::open(&d, None).unwrap();
    let mut made = s.kv.read(|r| r.tables()).unwrap();
    made.sort();
    let mut listed: Vec<&str> = TABLES.iter().map(|t| t.name()).collect();
    listed.sort_unstable();
    assert_eq!(made, listed);
}

#[test]
fn channels_messages_and_transmissions_are_kept() {
    let d = dir("keep");
    let s = Store::open(&d, None).unwrap();
    let c = s
        .put_channel(Channel {
            id: 0,
            name: "Crew".into(),
            description: String::new(),
            kind: Kind::Walkie {
                half_duplex: false,
                limit_s: 60,
            },
            access: Access::Open,
            record: true,
            talk_source: None,
            as_source: false,
            store_forward_s: None,
            jitter_start_ms: None,
            jitter_max_ms: None,
            latency: None,
            talkback: false,
            dispatch_line: false,
            voice: true,
            messaging: true,
        })
        .unwrap();
    assert_eq!(c.id, 1);
    let c2 = s
        .put_channel(Channel {
            id: 0,
            name: "B".into(),
            ..c.clone()
        })
        .unwrap();
    assert_eq!(c2.id, 2);
    assert_eq!(s.channels().unwrap().len(), 2);
    for i in 0..5 {
        s.add_message(&in_channel(1), "ann", &format!("m{i}"), 1000 + i)
            .unwrap();
    }
    s.add_message(&direct("bob", "ann"), "bob", "hi", 2000)
        .unwrap();
    let h = s.history(&in_channel(1), 3).unwrap();
    assert_eq!(
        h.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(),
        ["m2", "m3", "m4"]
    );
    let odd = |m: &Message| m.text.ends_with(['1', '3']);
    let h = s.history_where(&in_channel(1), 1, odd).unwrap();
    assert_eq!((h.len(), h[0].text.as_str()), (1, "m3"));
    assert_eq!(
        s.history_where(&in_channel(1), 9, odd).unwrap()[0].text,
        "m1"
    );
    assert_eq!(s.history(&direct("ann", "bob"), 10).unwrap().len(), 1);
    let id = s.next_transmission().unwrap();
    s.put_transmission(&Transmission {
        id,
        channel: Some(1),
        to: vec![],
        from: "ann".into(),
        start_ms: 5000,
        end_ms: 6000,
        frames: 50,
        handset: Some("Truck 12".into()),
        from_id: Some("driver:D1".into()),
        object: None,
        object_bytes: None,
        ..Default::default()
    })
    .unwrap();
    assert_eq!(s.transmissions_since(4000, 10, |_| true).unwrap().len(), 1);
    assert!(
        s.transmissions_since(5001, 10, |_| true)
            .unwrap()
            .is_empty()
    );
    assert_eq!(s.prune(7000).unwrap(), vec![(id, None)]);
    assert!(s.history(&in_channel(1), 10).unwrap().is_empty());
    drop(s);
    let s = Store::open(&d, None).unwrap();
    assert_eq!(s.channels().unwrap().len(), 2);
}

/// Handsets (§V.13) are kept, changed and removed; a record from before a field was
/// added loads with its default.
#[test]
fn handsets_are_kept() {
    let d = dir("handsets");
    let h: Handset = serde_json::from_value(serde_json::json!({
        "id": "habc", "name": "Truck 12", "created_ms": 1
    }))
    .unwrap();
    assert!(h.driver.is_none() && !h.revoked && h.secret_sha256.is_empty());
    {
        let s = Store::open(&d, None).unwrap();
        s.put_handset(&h).unwrap();
        s.put_handset(&Handset {
            id: "hdef".into(),
            name: "Truck 7".into(),
            revoked: true,
            ..h.clone()
        })
        .unwrap();
        s.remove_handset("hdef").unwrap();
    }
    let s = Store::open(&d, None).unwrap();
    assert_eq!(s.handsets().unwrap(), vec![h]);
    drop(s);
}

/// Transmissions picked by time, by id (paging back), by a filter in the scan, at most
/// a number (the newest), oldest or newest first.
#[test]
fn transmissions_are_picked() {
    let d = dir("pick");
    let s = Store::open(&d, None).unwrap();
    // Ids 1 to 10, started at 1000, 2000, … ; the even ones in channel 2.
    for i in 1..=10u64 {
        let id = s.next_transmission().unwrap();
        assert_eq!(id, i);
        s.put_transmission(&Transmission {
            id,
            channel: Some(if i % 2 == 0 { 2 } else { 1 }),
            to: Vec::new(),
            from: "ann".into(),
            start_ms: i as i64 * 1000,
            end_ms: i as i64 * 1000 + 500,
            frames: 1,
            handset: None,
            from_id: None,
            object: None,
            object_bytes: None,
            ..Default::default()
        })
        .unwrap();
    }
    let ids = |p: Pick, even: bool| -> Vec<u64> {
        s.transmissions(&p, |t| !even || t.channel == Some(2))
            .unwrap()
            .iter()
            .map(|t| t.id)
            .collect()
    };
    // The newest 3, oldest first (as before), or newest first.
    let three = Pick {
        limit: 3,
        ..Pick::default()
    };
    assert_eq!(ids(three.clone(), false), [8, 9, 10]);
    let newest = Pick {
        newest_first: true,
        ..three.clone()
    };
    assert_eq!(ids(newest.clone(), false), [10, 9, 8]);
    // The next page back.
    let back = Pick {
        before_id: Some(8),
        ..newest
    };
    assert_eq!(ids(back, false), [7, 6, 5]);
    // A time window: started at 3000 up to before 7000; the even ones.
    let window = Pick {
        since_ms: 3000,
        until_ms: Some(7000),
        ..Pick::default()
    };
    assert_eq!(ids(window.clone(), false), [3, 4, 5, 6]);
    assert_eq!(ids(window, true), [4, 6]);
    assert_eq!(ids(three, true), [6, 8, 10]);
    // The newest few looked at, matching or not.
    let few = Pick {
        look_at: 3,
        ..Pick::default()
    };
    assert_eq!(ids(few, true), [8, 10]);
    drop(s);
}

/// SOS records (raised, then acknowledged), notes, messages by range and channel, and
/// listens: kept, read back, pruned, and numbered on after a restart.
#[test]
fn sos_notes_messages_and_listens_are_kept() {
    let d = dir("timeline");
    let s = Store::open(&d, None).unwrap();
    let key = s.next_sos();
    let mut r = SosRecord {
        key,
        alert: 1,
        raised: SosFrom::Handset {
            handset_id: "H1".into(),
            handset: "Truck 3".into(),
            driver: Some("D1".into()),
        },
        from: "Dan".into(),
        from_id: Some("driver:D1".into()),
        first_ms: 1000,
        time_ms: 1000,
        count: 1,
        position: None,
        text: String::new(),
        ack_ms: None,
        by: None,
    };
    s.put_sos(&r);
    r.ack_ms = Some(3000);
    r.by = Some("ann".into());
    s.put_sos(&r);
    assert_eq!(s.sos_records(0, i64::MAX).unwrap(), [r.clone()]);
    assert_eq!(s.sos_records(2500, 2600).unwrap().len(), 1);
    assert!(s.sos_records(3001, i64::MAX).unwrap().is_empty());
    let note = |at_ms| Note {
        id: 0,
        kind: "note".into(),
        at_ms,
        end_ms: None,
        text: "x".into(),
        channel: Some(1),
        by: "ann".into(),
        made_ms: 0,
    };
    let n = s.add_note(note(2000)).unwrap();
    assert_eq!(n.id, 1);
    assert_eq!(s.notes(0, 5000).unwrap(), std::slice::from_ref(&n));
    assert!(s.notes(2001, 5000).unwrap().is_empty());
    s.add_message("c:1", "ann", "hi", 1500).unwrap();
    s.add_message("c:2", "ann", "there", 1600).unwrap();
    s.add_message(&direct("ann", "bob"), "ann", "psst", 1700)
        .unwrap();
    assert_eq!(s.messages_between(0, 5000, Some(1)).unwrap().len(), 1);
    assert_eq!(s.messages_between(0, 5000, None).unwrap().len(), 3);
    assert_eq!(
        s.messages_between(1550, 1650, None).unwrap()[0].text,
        "there"
    );
    let l = s.add_listened(7, "Sam", 1000, Some(5)).unwrap();
    let l2 = s.add_listened(8, "Kim", 4000, None).unwrap();
    let all = ListenedPick {
        limit: 10,
        ..Default::default()
    };
    assert_eq!(s.listened(&all).unwrap().entries, [l.clone(), l2.clone()]);
    // By recording, by time, and a page at a time.
    let of = |id: Option<&str>, from, to| ListenedPick {
        id: id.map(str::to_owned),
        from,
        to,
        ..Default::default()
    };
    let one = s.listened(&of(Some("7"), 0, u64::MAX)).unwrap();
    assert_eq!(one.entries, std::slice::from_ref(&l));
    let late = s.listened(&of(None, 2, u64::MAX)).unwrap();
    assert_eq!(late.entries, std::slice::from_ref(&l2));
    let early = s.listened(&of(None, 0, 1)).unwrap();
    assert_eq!(early.entries, std::slice::from_ref(&l));
    assert!(s.listened(&of(None, 5, u64::MAX)).unwrap().is_empty());
    let mut paged = ListenedPick {
        limit: 1,
        ..Default::default()
    };
    let first = s.listened(&paged).unwrap();
    assert_eq!((first.entries[0].seq, first.next), (l.seq, Some(l.seq)));
    paged.after = l.seq;
    let second = s.listened(&paged).unwrap();
    assert_eq!((second.entries[0].seq, second.next), (l2.seq, None));
    // Before 2500: the SOS (acknowledged at 3000) stays, the note and messages go.
    s.prune(2500).unwrap();
    assert_eq!(s.sos_records(0, i64::MAX).unwrap().len(), 1);
    assert!(s.notes(0, i64::MAX).unwrap().is_empty());
    assert!(s.messages_between(0, i64::MAX, None).unwrap().is_empty());
    assert_eq!(s.prune_listened(2000).unwrap(), 1);
    assert_eq!(s.listened(&all).unwrap().entries, [l2]);
    assert!(s.remove_note(n.id).is_ok_and(|gone| !gone));
    drop(s);
    let s = Store::open(&d, None).unwrap();
    assert_eq!(s.next_sos(), key + 1);
    assert_eq!(s.add_note(note(1)).unwrap().id, 2);
    assert_eq!(s.add_listened(9, "Lee", 5000, None).unwrap().seq, l.seq + 2);
}

/// A store whose failed writes are tried again at once.
fn quick() -> WriteSettings {
    WriteSettings {
        retry_first: std::time::Duration::from_millis(10),
        retry_max: std::time::Duration::from_millis(40),
        stop_wait: std::time::Duration::from_millis(50),
        ..WriteSettings::default()
    }
}

fn written(s: &Store) {
    let within = std::time::Duration::from_secs(10);
    idn_common::testing::wait_for("written", within, || s.flush().is_ok());
}

fn texts(s: &Store) -> Vec<String> {
    let all = s.history("c:1", 1000).unwrap();
    all.into_iter().map(|m| m.text).collect()
}

fn entry(id: u64) -> Transmission {
    Transmission {
        id,
        from: "ann".into(),
        start_ms: 1,
        end_ms: 2,
        frames: 3,
        ..Default::default()
    }
}

fn sos(key: u64) -> SosRecord {
    SosRecord {
        key,
        alert: key,
        raised: SosFrom::Handset {
            handset_id: "h1".into(),
            handset: "Truck 1".into(),
            driver: None,
        },
        from: "Dan".into(),
        from_id: None,
        first_ms: 1000,
        time_ms: 1000,
        count: 1,
        position: None,
        text: String::new(),
        ack_ms: None,
        by: None,
    }
}

/// An acknowledged SOS stays so, whatever open record of it comes after (a press that
/// was overtaken by the acknowledgement): it isn't opened again at the next start.
#[test]
fn an_acknowledged_sos_stays_acknowledged() {
    let d = idn_common::testing::TempDir::new("voice-store-sos-ack");
    let s = Store::open(d.path(), None).unwrap();
    s.put_sos(&SosRecord {
        ack_ms: Some(2000),
        by: Some("ann".into()),
        ..sos(1)
    });
    s.put_sos(&SosRecord { count: 2, ..sos(1) });
    s.put_sos(&sos(2));
    s.flush().unwrap();
    // One of a later write too.
    s.put_sos(&SosRecord { count: 3, ..sos(1) });
    s.flush().unwrap();
    let open: Vec<u64> = s.open_sos(0).unwrap().0.iter().map(|r| r.key).collect();
    assert_eq!(open, [2]);
    let all = s.sos_records(0, i64::MAX).unwrap();
    let first = all.iter().find(|r| r.key == 1).unwrap();
    assert_eq!(first.by.as_deref(), Some("ann"));
}

/// An SOS record is a handset's or a person's, and reads back as what it was written.
#[test]
fn an_sos_record_is_a_handsets_or_a_persons() {
    let h = sos(1);
    let v = serde_json::to_value(&h).unwrap();
    assert_eq!(v["handset_id"], "h1");
    assert_eq!(v["handset"], "Truck 1");
    assert!(v.get("person_id").is_none() && v.get("raised").is_none());
    assert_eq!(serde_json::from_value::<SosRecord>(v).unwrap(), h);
    let p = SosRecord {
        raised: SosFrom::Person {
            person_id: "U17".into(),
            person: "Lee Ann".into(),
        },
        position: Some(serde_json::json!({"lat": 1.5, "lon": 2.0})),
        ..sos(2)
    };
    let bytes = serde_json::to_vec(&p).unwrap();
    assert_eq!(serde_json::from_slice::<SosRecord>(&bytes).unwrap(), p);
    assert!(p.raised.handset_id().is_none());
    assert!(p.raised.is_same(&p.raised) && !p.raised.is_same(&h.raised));
}
