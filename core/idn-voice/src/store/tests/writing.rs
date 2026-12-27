//! What the store can't take at once: kept, written later, bounded.

use super::*;
use crate::store::writer::ENTRY_SIZE;

/// While the store takes no writes, what is handed in is kept (said in the status, no
/// reader held up, no change made to what isn't written) and written in its order
/// once it does.
#[test]
fn what_cant_be_written_is_kept_and_written_later() {
    let d = dir("refused");
    let s = Store::open_with(&d, None, quick()).unwrap();
    let told = Arc::new(Mutex::new(Vec::new()));
    let t2 = told.clone();
    s.on_indexed(move |id| t2.lock_ok().push(id));
    s.add_message("c:1", "ann", "before", 1).unwrap();
    s.flush().unwrap();
    assert_eq!(s.write_status(), WriteStatus::default());
    s.refuse_writes(true);
    // (More than one write's worth.)
    for i in 0..600 {
        s.add_message("c:1", "ann", &format!("m{i}"), 2 + i)
            .unwrap();
    }
    let id = s.next_transmission().unwrap();
    s.put_transmission_when_recorded(move || Some(entry(id)));
    s.put_sos(&sos(s.next_sos()));
    assert!(s.flush().is_err());
    let w = s.write_status();
    assert_eq!((w.waiting, w.lost), (602, 0));
    assert!(w.last_error.is_some() && w.failing_since_ms.is_some());
    assert_eq!(texts(&s), ["before"], "what is written");
    assert!(s.transmission(id).is_err(), "not known to be missing");
    assert!(s.remove_transmission(id).is_err());
    assert!(s.prune(i64::MAX).is_err());
    assert!(told.lock_ok().is_empty());
    s.refuse_writes(false);
    written(&s);
    assert_eq!(s.write_status(), WriteStatus::default());
    let want: Vec<String> = std::iter::once("before".to_owned())
        .chain((0..600).map(|i| format!("m{i}")))
        .collect();
    assert_eq!(texts(&s), want);
    assert_eq!(s.transmission(id).unwrap(), Some(entry(id)));
    assert_eq!(*told.lock_ok(), [id]);
    assert_eq!(s.sos_records(0, i64::MAX).unwrap().len(), 1);
    assert!(!d.join(WAITING_FILE).exists());
}

/// A recording whose file isn't closed (its disk doesn't answer) holds up nothing else:
/// messages are written and read, the status says why it waits, and once the disk
/// answers it is listed.
#[test]
fn a_disk_that_doesnt_answer_holds_up_its_recordings_alone() {
    let d = dir("disk-away");
    let writes = WriteSettings {
        flush_wait: std::time::Duration::from_millis(200),
        ..quick()
    };
    let s = Store::open_with(&d, None, writes).unwrap();
    let (go, answers) = mpsc::channel::<()>();
    let id = s.next_transmission().unwrap();
    s.put_transmission_when_recorded(move || {
        let _ = answers.recv();
        Some(entry(id))
    });
    s.add_message("c:1", "ann", "meanwhile", 1).unwrap();
    assert!(s.flush().is_err());
    assert_eq!(texts(&s), ["meanwhile"]);
    assert!(s.transmission(id).is_err(), "not known to be missing");
    assert_eq!(s.write_status().last_error.as_deref(), Some(DISK_AWAY));
    go.send(()).unwrap();
    written(&s);
    assert_eq!(s.transmission(id).unwrap(), Some(entry(id)));
    assert_eq!(s.write_status(), WriteStatus::default());
}

/// A stop while the store takes no writes: what waited is written at the next start,
/// marked for the bucket, its numbers not given again; an entry changed since isn't
/// put back as it was.
#[test]
fn what_waits_at_a_stop_is_written_at_the_next_start() {
    let d = dir("refused-stop");
    {
        let s = Store::open_with(&d, None, quick()).unwrap();
        s.put_transmission(&Transmission {
            protected: true,
            ..entry(1)
        })
        .unwrap();
        s.put_sos(&SosRecord {
            ack_ms: Some(5),
            ..sos(1)
        });
        s.flush().unwrap();
        s.refuse_writes(true);
        s.add_message("c:1", "ann", "late", 1).unwrap();
        s.put_transmission(&entry(1)).unwrap();
        s.put_transmission_when_recorded(|| Some(entry(2)));
        s.put_sos(&sos(1));
        s.put_sos(&sos(2));
    }
    assert!(d.join(WAITING_FILE).exists());
    let s = Store::open_with(&d, None, quick()).unwrap();
    assert_eq!(s.next_transmission().unwrap(), 3);
    assert_eq!(s.next_sos(), 3);
    assert_eq!(s.add_message("c:1", "ann", "after", 2).unwrap().seq, 2);
    // (Not before it is asked for: the hooks come first.)
    s.flush().unwrap();
    assert!(d.join(WAITING_FILE).exists());
    assert_eq!(s.transmission(2).unwrap(), None);
    s.on_recorded(|_| {});
    s.take_up_waiting();
    s.flush().unwrap();
    assert!(!d.join(WAITING_FILE).exists());
    assert_eq!(texts(&s), ["late", "after"]);
    assert!(s.transmission(1).unwrap().unwrap().protected);
    assert!(s.transmission(2).unwrap().is_some());
    assert_eq!(s.clip_uploads().unwrap(), [2]);
    let open: Vec<u64> = s.open_sos(0).unwrap().0.iter().map(|r| r.key).collect();
    assert_eq!(open, [2]);
}

/// Past what is kept waiting a message is refused, told to its sender; an SOS and a
/// recording's entry still have room, then are counted as lost.
#[test]
fn what_waits_is_bounded() {
    let d = dir("refused-full");
    let few = WriteSettings {
        waiting_max: 4 * ENTRY_SIZE,
        ..quick()
    };
    let s = Store::open_with(&d, None, few).unwrap();
    s.refuse_writes(true);
    let taken = (0..10)
        .filter(|i| s.add_message("c:1", "ann", "hi", *i).is_ok())
        .count();
    assert_eq!(taken, 3);
    assert_eq!(s.write_status().lost, 0);
    for k in 1..=10 {
        s.put_sos(&sos(k));
    }
    let w = s.write_status();
    assert_eq!((w.waiting, w.lost), (7, 6));
    s.refuse_writes(false);
    written(&s);
    assert_eq!(texts(&s).len(), 3);
    assert_eq!(s.sos_records(0, i64::MAX).unwrap().len(), 4);
    assert_eq!(s.add_message("c:1", "ann", "again", 20).unwrap().seq, 4);
}
