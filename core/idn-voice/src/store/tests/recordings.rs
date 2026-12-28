//! A recording's mark to be sent, its waveform, and all that is its own gone with it.

use super::*;

/// Where a recording is being put is noted before it is: put elsewhere the next time, or
/// removed before it was confirmed, what the first try may have left is to be removed.
#[test]
fn an_upload_not_confirmed_is_not_forgotten() {
    let d = dir("put-to");
    let s = Store::open_with(&d, None, quick()).unwrap();
    s.on_recorded(|_| {});
    s.put_transmission_when_recorded(|| Some(entry(1)));
    s.flush().unwrap();
    assert_eq!(s.clip_uploads().unwrap(), [1]);
    let at = |key: &str, location: &str| ClipAt {
        key: key.into(),
        place: Some(ClipPlace {
            location: location.into(),
            folder: "voice".into(),
        }),
    };
    let (one, renamed, other) = (at("gate/1", "a"), at("door/1", "a"), at("door/1", "b"));
    assert_eq!(s.clip_upload_to(1, &one).unwrap(), PutTo::Go);
    assert_eq!(s.clip_upload_to(1, &one).unwrap(), PutTo::Go);
    assert!(s.clip_deletes().unwrap().is_empty());
    // Its channel's name changed; then the setting.
    assert_eq!(s.clip_upload_to(1, &renamed).unwrap(), PutTo::Moved);
    assert_eq!(s.clip_deletes().unwrap(), std::slice::from_ref(&one));
    assert_eq!(s.clip_upload_to(1, &other).unwrap(), PutTo::Moved);
    assert_eq!(s.clip_uploads().unwrap(), [1]);
    // Back to where an object is still to be removed: only once it is.
    assert_eq!(s.clip_upload_to(1, &renamed).unwrap(), PutTo::Wait);
    // Removed: one key in two places, each removed by itself.
    s.remove_transmission(1).unwrap();
    assert!(s.clip_uploads().unwrap().is_empty());
    let mut owed = s.clip_deletes().unwrap();
    owed.sort();
    assert_eq!(owed, [renamed.clone(), other.clone(), one.clone()]);
    s.clip_delete_done(&renamed).unwrap();
    assert!(!s.clip_delete_owed(&renamed).unwrap());
    assert!(s.clip_delete_owed(&other).unwrap() && s.clip_delete_owed(&one).unwrap());
}

/// A waveform.
fn waveform(pairs: &str) -> Peaks {
    Peaks {
        per_s: 50,
        pairs: pairs.into(),
    }
}

/// A transcript in `language`.
fn words(language: &str) -> Transcript {
    Transcript {
        language: language.into(),
        model: "small".into(),
        made_ms: 1,
        duration_ms: 1,
        text: "copy that".into(),
        segments: Vec::new(),
    }
}

/// The three ways a recording goes (removed, removed unless protected, by its age) each
/// leave nothing of it: its entry, that its sound is here, its waveform, its transcripts,
/// its mark to be sent; what was or may have been put in the bucket is owed. Who listened
/// to it is kept, and so is all of a recording that stays.
#[test]
fn a_recording_goes_whole_each_way() {
    type Way = fn(&Store);
    let ways: [(&str, Way); 3] = [
        ("removed", |s| {
            for id in [1, 2] {
                assert_eq!(s.remove_transmission(id).unwrap().unwrap().id, id);
            }
        }),
        ("unprotected", |s| {
            for id in [1, 2] {
                let gone = s.remove_unprotected(id).unwrap();
                assert!(matches!(gone, Removal::Gone(t) if t.id == id));
            }
        }),
        ("aged", |s| {
            let gone = s.prune(500).unwrap();
            assert_eq!(gone.iter().map(|g| g.0).collect::<Vec<_>>(), [1, 2]);
            assert_eq!((&gone[0].1, &gone[1].1), (&None, &Some(put(2))));
        }),
    ];
    fn put(id: u64) -> ClipAt {
        ClipAt {
            key: format!("gate/{id}"),
            place: Some(ClipPlace {
                location: "a".into(),
                folder: "voice".into(),
            }),
        }
    }
    for (name, way) in ways {
        let d = dir(&format!("whole-{name}"));
        let s = Store::open_with(&d, None, quick()).unwrap();
        s.on_recorded(|_| {});
        for id in [1, 2, 3] {
            let end_ms = if id == 3 { 1000 } else { 2 };
            s.put_transmission_when_recorded(move || {
                Some(Transmission {
                    end_ms,
                    ..entry(id)
                })
            });
        }
        s.flush().unwrap();
        assert_eq!(s.transmission_ids().unwrap().len(), 3);
        for id in [1, 2, 3] {
            assert!(
                s.set_analysis(id, Some(waveform("AAAA")), Some(-20.0))
                    .unwrap()
            );
            for language in ["en", "es"] {
                assert!(s.put_transcript(id, &words(language)).unwrap());
            }
            assert_eq!(s.clip_upload_to(id, &put(id)).unwrap(), PutTo::Go);
            s.add_listened(id, "Sam", 1, None).unwrap();
        }
        // (The second is in the bucket, the first on its way there.)
        assert!(s.set_object(2, &put(2), 10).unwrap());
        way(&s);
        let here = s.sounds_here();
        for id in [1, 2] {
            assert_eq!(s.transmission(id).unwrap(), None, "{name}");
            assert!(s.transcripts_of(id).unwrap().is_empty(), "{name}");
            let peaks = s.kv.read(|r| r.get(PEAKS, &id)).unwrap();
            assert_eq!(peaks, None, "{name}");
            assert_eq!(here.has(id), Some(false), "{name}");
        }
        assert_eq!(s.clip_uploads().unwrap(), [3], "{name}");
        let mut owed = s.clip_deletes().unwrap();
        owed.sort();
        assert_eq!(owed, [put(1), put(2)], "{name}");
        assert_eq!(s.transcripts_of(3).unwrap().len(), 2, "{name}");
        let third = s.transmission_with_peaks(3).unwrap().unwrap();
        assert_eq!(third.peaks, Some(waveform("AAAA")), "{name}");
        assert_eq!(here.has(3), Some(true), "{name}");
        let all = ListenedPick {
            limit: 10,
            ..Default::default()
        };
        assert_eq!(s.listened(&all).unwrap().len(), 3, "{name}");
    }
}

/// The clean-up goes in small writes: each is told, it stops when asked to, and the next
/// one takes what was left. What was protected meanwhile stays.
#[test]
fn the_clean_up_goes_in_small_writes_and_stops_when_asked() {
    let d = dir("batches");
    let s = Store::open_with(&d, None, quick()).unwrap();
    let many = PRUNE_BATCH as u64 * 2 + 1;
    for id in 1..=many {
        s.put_transmission(&entry(id)).unwrap();
        s.add_message("c:1", "ann", "old", 1).unwrap();
    }
    s.add_message("c:1", "ann", "new", 1000).unwrap();
    s.flush().unwrap();
    // Stopped after the first write.
    let mut told = Vec::new();
    s.prune_batches(500, Numbers::ALL, |gone| {
        told.push(gone.len());
        false
    })
    .unwrap();
    assert_eq!(told, [PRUNE_BATCH]);
    assert_eq!(
        s.transmission_ids().unwrap().len() as u64,
        many - PRUNE_BATCH as u64
    );
    assert_eq!(s.history("c:1", 1000).unwrap().len() as u64, many + 1);
    // The rest; the last one protected once the clean-up has begun.
    let mut ids = Vec::new();
    s.prune_batches(500, Numbers::ALL, |gone| {
        if ids.is_empty() {
            s.set_protected(many, Some(("ann", 1))).unwrap();
        }
        ids.extend(gone.into_iter().map(|g| g.0));
        true
    })
    .unwrap();
    let want: Vec<u64> = (PRUNE_BATCH as u64 + 1..many).collect();
    assert_eq!(ids, want);
    assert_eq!(s.sounds_here().has(many - 1), Some(false));
    assert!(s.transmission(many).unwrap().is_some_and(|t| t.protected));
    assert_eq!(texts(&s), ["new"]);
}

/// Where the three ways differ: an entry that can't be read is removed when asked by its
/// number, is missing to a removal that must know it isn't protected, and is no recording
/// of any age.
#[test]
fn an_entry_that_cant_be_read_goes_only_when_named() {
    let d = dir("unread");
    let s = Store::open_with(&d, None, quick()).unwrap();
    s.kv.write(|w| {
        w.insert(TRANSMISSIONS, &4, &b"noise"[..])?;
        w.insert(CLIP_UPLOADS, &4, &[][..])
    })
    .unwrap();
    let rows = || s.kv.read(|r| r.len(TRANSMISSIONS)).unwrap();
    assert!(s.prune(i64::MAX).unwrap().is_empty());
    assert_eq!(s.remove_unprotected(4).unwrap(), Removal::Missing);
    assert_eq!((rows(), s.clip_uploads().unwrap()), (1, vec![4]));
    assert_eq!(s.remove_transmission(4).unwrap(), None);
    assert_eq!((rows(), s.clip_uploads().unwrap()), (0, vec![]));
}

/// The clean-up leaves every record it can't read where it is, of every kind and whatever the
/// time asked for, and counts them; those it can read go.
#[test]
fn a_record_that_cant_be_read_is_never_old() {
    let d = dir("unread-kinds");
    let s = Store::open_with(&d, None, quick()).unwrap();
    s.add_message("c:1", "ann", "old", 1).unwrap();
    s.add_listened(1, "Sam", 1, None).unwrap();
    s.add_note(Note {
        id: 0,
        kind: "note".into(),
        at_ms: 1,
        end_ms: None,
        text: "old".into(),
        channel: None,
        by: "ann".into(),
        made_ms: 1,
    })
    .unwrap();
    s.flush().unwrap();
    let noise = &b"noise"[..];
    s.kv.write(|w| {
        w.insert(TRANSMISSIONS, &90, noise)?;
        w.insert(MESSAGES, messages::message_key("c:1", 90).as_slice(), noise)?;
        w.insert(SOS_LOG, &90, noise)?;
        w.insert(NOTES, &90, noise)?;
        w.insert(LISTENED, &90, noise)
    })
    .unwrap();
    assert_eq!(s.records_unread(), 0, "not looked at yet");
    for _ in 0..2 {
        s.prune(i64::MAX).unwrap();
        s.prune_listened(i64::MAX).unwrap();
        let rows = s.kv.read(|r| {
            Ok([
                r.len(TRANSMISSIONS)?,
                r.len(MESSAGES)?,
                r.len(SOS_LOG)?,
                r.len(NOTES)?,
                r.len(LISTENED)?,
            ])
        });
        assert_eq!(rows.unwrap(), [1; 5]);
        assert_eq!(s.records_unread(), 5);
    }
}

/// A waveform is kept by itself: read when asked for, not with the entry. One an entry
/// carries from before is given all the same, until it is made again, and goes with it.
#[test]
fn waveforms_are_read_when_asked_for() {
    let d = dir("peaks");
    let s = Store::open_with(&d, None, quick()).unwrap();
    s.put_transmission(&entry(1)).unwrap();
    s.put_transmission(&Transmission {
        peaks: Some(waveform("AH+B")),
        analysed: true,
        ..entry(2)
    })
    .unwrap();
    s.put_transmission(&entry(3)).unwrap();
    assert!(
        s.set_analysis(1, Some(waveform("AAAA")), Some(-20.0))
            .unwrap()
    );
    assert!(!s.set_analysis(9, Some(waveform("AAAA")), None).unwrap());
    let peaks = || -> Vec<Option<String>> {
        let all = s.transmissions_with_peaks(&Pick::default(), |_| true);
        let pairs = |t: Transmission| t.peaks.map(|p| p.pairs);
        all.unwrap().into_iter().map(pairs).collect()
    };
    let some = |p: &str| Some(p.to_owned());
    assert_eq!(peaks(), [some("AAAA"), some("AH+B"), None]);
    // Not in the entry, whose other fields are as they were.
    let t = s.transmission(1).unwrap().unwrap();
    assert_eq!(
        (t.peaks, t.loudness_db, t.analysed),
        (None, Some(-20.0), true)
    );
    let rows = || s.kv.read(|r| r.len(PEAKS)).unwrap();
    assert_eq!(rows(), 1, "none for a recording there is none of");
    // What the entry carries stays as it is through another change of it.
    s.set_protected(2, Some(("ann", 5))).unwrap().unwrap();
    assert_eq!(peaks()[1], some("AH+B"));
    // Made again: the new one, the old no longer in the entry.
    assert!(s.set_analysis(2, Some(waveform("AQID")), None).unwrap());
    assert_eq!(peaks()[1], some("AQID"));
    assert_eq!(s.transmission(2).unwrap().unwrap().peaks, None);
    assert!(s.set_analysis(2, None, None).unwrap());
    assert_eq!(peaks()[1], None);
    // An entry put in place of another brings its own waveform, or none.
    s.put_transmission(&entry(1)).unwrap();
    assert_eq!(peaks(), [None, None, None]);
    assert_eq!(rows(), 0);
}
