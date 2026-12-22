use super::*;

/// What only says how a file is written doesn't keep destinations from sharing an encode.
#[test]
fn file_settings_share_an_encode() {
    let a = StreamSettings::default();
    assert_eq!(a.file_buffer_mb, 256);
    let b = StreamSettings {
        file_buffer_mb: 1024,
        file_finish: Duration::from_secs(300),
        ..a.clone()
    };
    assert!(a != b && a.same_encode(&b));
    let c = StreamSettings {
        video_mbps: 12.0,
        ..a.clone()
    };
    assert!(!a.same_encode(&c));
}

/// A recording stopped whose file couldn't be finished is in the status until it is removed
/// again; one finished well isn't.
#[test]
fn a_stopped_recording_that_failed_is_still_said() {
    let gw = Gateway::new(Arc::new(Ffmpeg::probe()));
    let settings = StreamSettings::default();
    let bad = testing::recording("/nowhere/bad.mp4".into(), &settings);
    let good = testing::recording("/nowhere/good.mp4".into(), &settings);
    let g = testing::group(vec![bad.clone(), good.clone()]);
    gw.groups.lock_ok().push(g);
    gw.remove(bad.id);
    gw.remove(good.id);
    assert_eq!(gw.finishing(), 2);
    assert!(gw.status().is_empty());
    bad.set(State::Failed("no space left".into()));
    good.set(State::Done);
    assert_eq!(gw.finishing(), 0);
    let st = gw.status();
    assert_eq!(st.len(), 1);
    assert_eq!(st[0].id, bad.id);
    assert_eq!(st[0].state, State::Failed("no space left".into()));
    gw.remove(bad.id);
    assert!(gw.status().is_empty());
}
