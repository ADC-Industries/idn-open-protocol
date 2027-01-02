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
    let d = StreamSettings {
        bits: Bits::Eight,
        ..a.clone()
    };
    assert_eq!(a.bits, Bits::Auto);
    assert!(!a.same_encode(&d));
}

/// While the sender's clock has another name than this machine's, each encode goes on by the
/// sound's numbers for as long as its own settings say; one that doesn't gets the same sound
/// without them.
#[test]
fn a_changed_clock_name_is_carried_as_each_encode_is_set() {
    use idn_sound::time::Account;
    let gw = Gateway::new(Arc::new(Ffmpeg::probe()));
    for carry in [30, 0] {
        let mut g = testing::group(Vec::new());
        let own = Arc::get_mut(&mut g).expect("nobody else has it");
        own.settings.sound_carry = Duration::from_secs(carry);
        gw.groups.lock_ok().push(g);
    }
    let zero = Instant::now();
    let base = 1_600_000_000 * 10_000_000i64;
    let start = numbered::number_at(base, 48_000);
    // The numbers each encode gets with the block `ms` after the start.
    let numbers = |ms: i64, of: u64| -> Vec<Option<i64>> {
        let at = base + ms * 10_000;
        let first = start + ms * 48;
        let f = TappedFrame::sound(vec![vec![0.25f32; 480]; 2], 48_000, (25, 1), at, at)
            .with_account(Some(Account::taken(first, 48_000, Clock::Site(of))));
        let now = zero + Duration::from_millis(ms as u64);
        gw.send_at(&f, || Some(Clock::Site(1)), now);
        let groups = gw.groups.lock_ok();
        let last = |g: &Arc<Group>| {
            let f = g.input.lock_ok().pop_front().expect("sent");
            assert_eq!(f.audio[0].len(), 480);
            f.account.map(|a| a.first - start)
        };
        groups.iter().map(last).collect()
    };
    assert_eq!(numbers(0, 1), [Some(0), Some(0)]);
    assert_eq!(numbers(10, 2), [Some(480), None]);
    assert_eq!(numbers(20, 2), [Some(960), None]);
    assert_eq!(numbers(30, 1), [Some(1_440), Some(1_440)]);
}

/// A recording with sound tracks of its own takes an output's pictures as one of the output
/// takes them: on the GPU where they are there, so nobody brings them into memory for it, and
/// only while it records; the output's sound isn't among them.
#[test]
fn an_outputs_pictures_alone_are_taken_as_the_whole_output_is() {
    use idn_open_protocol::api::{AudioBlock, OutputConfig, Publisher, PublisherConfig};
    use idn_open_protocol::shq::Plane;
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .expect("a publisher");
    let out = Output::new(&publisher, OutputConfig::new("Tracks")).expect("an output");
    let gw = Arc::new(Gateway::new(Arc::new(Ffmpeg::probe())));
    let d = idn_common::testing::TempDir::new("idn-gateway-pictures");
    let dest = testing::recording(d.join("tracks.mp4"), &StreamSettings::default());
    let g = testing::group(vec![dest]);
    gw.groups.lock_ok().push(g.clone());
    let _tap = gw.attach_pictures(&out);
    assert!(out.pictures_taken(), "it records");
    #[cfg(feature = "gpu")]
    {
        assert!(out.gpu_taps_wanting());
        assert!(!out.taps_want_samples(), "on the GPU where they are there");
    }
    assert!(gw.sdr.load(Ordering::Relaxed), "it knows the output's");
    let plane = |w: usize| Plane {
        width: w,
        height: 36,
        data: vec![120; w * 36],
    };
    out.send_planes(idn_open_protocol::api::PlanarFrame {
        width: 64,
        height: 36,
        planes: Arc::new(vec![plane(64), plane(32), plane(32)]),
        audio: Some(AudioBlock::new(48_000, vec![vec![0.5; 480]; 2])),
        ..Default::default()
    })
    .expect("sent");
    let came: Vec<_> = (g.input.lock_ok().iter())
        .map(|f| (f.width, f.audio.is_empty()))
        .collect();
    assert_eq!(came, [(64, true)], "the picture, and no sound");
    // Nothing recorded any more: nothing wanted.
    g.dests.lock_ok().clear();
    assert!(!out.pictures_taken());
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

/// A recording set to an encoder of its own shares none, and has its own key frame distance;
/// the streams beside it go on sharing theirs, whatever is set for recordings.
#[test]
fn a_recording_with_its_own_encoder_shares_none() {
    let ff = Arc::new(Ffmpeg::probe());
    let shared = StreamSettings::default();
    assert!(!shared.own_recording, "off unless asked for");
    if !ff.file_codecs().contains(&shared.codec) {
        idn_common::testing::skip("ffmpeg", "no H.264 encoder in this FFmpeg");
        return;
    }
    let own = StreamSettings {
        own_recording: true,
        recording_keyframe: Duration::from_secs(5),
        ..shared.clone()
    };
    assert!(shared.same_encode(&own));
    let gw = Gateway::new(ff);
    gw.set_rate(48_000);
    let file = |n: u32| Destination::File(format!("/nowhere/{n}.mp4").into(), Container::Mp4);
    let stream = || Destination::Srt("srt://127.0.0.1:9".into());
    gw.add_with(stream(), shared.clone(), false).unwrap();
    gw.add_with(stream(), own.clone(), false).unwrap();
    gw.add_with(file(1), shared, false).unwrap();
    assert_eq!(gw.encodes(), 1);
    gw.add_with(file(2), own.clone(), false).unwrap();
    gw.add_with(file(3), own, false).unwrap();
    assert_eq!(gw.encodes(), 3);
    let every: Vec<u64> = gw
        .groups
        .lock_ok()
        .iter()
        .map(|g| g.key_every().as_secs())
        .collect();
    assert_eq!(every, [2, 5, 5]);
}
