use super::*;
use idn_display_proto::proto::Showing;
use idn_open_protocol::input::{InputConfig, VideoHeader};

struct NoVideo;
impl VideoOut for NoVideo {
    fn frame(&mut self, _: CompressedVideo, _: When) -> io::Result<()> {
        Ok(())
    }
    fn poll(&mut self) -> Option<((u32, u32), u16)> {
        None
    }
    fn rotate(&mut self, _: u16) {}
    fn reset(&mut self) {}
    fn counts(&self) -> (u64, u64, u64) {
        (0, 0, 0)
    }
}
struct NoAudio;
impl AudioOut for NoAudio {
    fn open(&mut self) -> Option<TimedIn> {
        None
    }
    fn stop(&mut self) {}
}

fn config() -> PlayerConfig {
    PlayerConfig {
        receiver_name: "TEST (Display)".into(),
        codecs: vec![Codec::Hevc, Codec::H264],
        discovery_server: None,
        mdns_fallback: true.into(),
        secure: None,
        folders: vec![],
        surface: (1920, 1080),
        state_dir: None,
        fingerprint: String::new(),
        decode_limit: DecodeLimit::Auto,
        keepup: KeepUpSettings::default(),
        together: Settings::default(),
    }
}

fn player() -> Player {
    Player::start(config(), Box::new(NoVideo), Box::new(NoAudio))
}

fn until(p: &Player, f: impl Fn(&Out) -> bool) -> Option<Out> {
    let end = Instant::now() + Duration::from_secs(5);
    while Instant::now() < end {
        if let Some(o) = p.next(Duration::from_millis(100))
            && f(&o)
        {
            return Some(o);
        }
    }
    None
}

#[test]
fn a_new_player_is_idle_and_reports_its_status() {
    let p = player();
    let s = until(&p, |o| matches!(o, Out::Screen(FromChild::Status { .. })));
    let Some(Out::Screen(FromChild::Status { status })) = s else {
        panic!("no status")
    };
    assert_eq!(status.state, State::Idle);
    assert_eq!(status.showing, Showing::Black);
    assert_eq!(status.stats.screen_size, [1920, 1080]);
    // Automatic, no step taken: no limit but the screen's size.
    let d = status.stats.decode_limit.expect("decode_limit");
    assert_eq!((d.limit.as_str(), d.why.as_str()), ("none", "auto"));
    assert!(d.since > 0);
}

/// A decoder that shows one in `one_in` of the pictures it is given while it has a
/// Surface, and lets all go without one.
#[derive(Clone, Default)]
struct OnSurface(Arc<Mutex<Decoder>>);
#[derive(Default)]
struct Decoder {
    surface: bool,
    one_in: u64,
    given: u64,
    shown: u64,
    new: bool,
    silent: bool,
}
impl VideoOut for OnSurface {
    fn frame(&mut self, _: CompressedVideo, _: When) -> io::Result<()> {
        let mut d = self.0.lock_ok();
        if d.surface {
            d.given += 1;
            if d.given.is_multiple_of(d.one_in) {
                d.shown += 1;
                d.new = true;
            }
        }
        Ok(())
    }
    fn poll(&mut self) -> Option<((u32, u32), u16)> {
        std::mem::take(&mut self.0.lock_ok().new).then_some(((1920, 1080), 0))
    }
    fn rotate(&mut self, _: u16) {}
    fn reset(&mut self) {}
    fn has_surface(&self) -> bool {
        self.0.lock_ok().surface
    }
    fn silent(&mut self) -> bool {
        std::mem::take(&mut self.0.lock_ok().silent)
    }
    fn counts(&self) -> (u64, u64, u64) {
        (self.0.lock_ok().shown, 0, 0)
    }
}

fn picture(n: i64) -> InputEvent {
    InputEvent::Compressed(CompressedVideo {
        header: VideoHeader {
            fourcc: Codec::H264.fourcc(),
            width: 1920,
            height: 1080,
            frame_rate_n: 60,
            frame_rate_d: 1,
            aspect_ratio: 16.0 / 9.0,
            field_id: 0,
            stream: 1,
            timecode: n,
            timestamp: 0,
            metadata: None,
        },
        codec: Codec::H264,
        keyframe: n % 60 == 0,
        data: Vec::new(),
        extra: Vec::new(),
        pts: n,
        dts: n,
        received: Instant::now(),
        present_at: None,
        present_site_us: None,
    })
}

/// A new feed that doesn't come says why while the one before it is still shown, each
/// reason once; connected, it has none.
#[test]
fn a_change_of_feed_that_fails_says_why() {
    let source = "NOWHERE (Nothing)";
    let input = Input::open(InputConfig::new(source)).unwrap();
    let t0 = Instant::now();
    let mut rx = Rx::new(Feed::Lan(input), source.into(), (None, None), t0);
    let lost = |why: &str| InputEvent::State(ConnectionState::Lost(why.into()));
    assert_eq!(rx.note(&picture(1), t0), None);
    assert_eq!(rx.note(&lost("refused"), t0), Some("refused"));
    assert_eq!(rx.note(&lost("refused"), t0), None, "said already");
    let e = InputEvent::Error("not a site's".into());
    assert_eq!(rx.note(&e, t0), Some("not a site's"));
    assert_eq!(rx.trouble.as_deref(), Some("not a site's"));
    let at = "127.0.0.1:5961".parse().unwrap();
    let up = InputEvent::State(ConnectionState::Connected(at));
    assert_eq!(rx.note(&up, t0), None);
    assert_eq!(rx.trouble, None);
}

/// No channel chosen: none asked for, not every one.
#[test]
fn no_channel_chosen_asks_for_none() {
    let mut run = Run::new(
        config(),
        Box::new(NoVideo),
        Box::new(NoAudio),
        Default::default(),
    );
    let mut asked = |channels: &[u16]| {
        let mut s = idn_display_proto::proto::Settings::default();
        s.audio.channels = channels.to_vec();
        run.screen.set_settings(s);
        run.input_config("NOWHERE (Nothing)", None).audio_channels
    };
    assert_eq!(asked(&[]), Some(vec![]));
    assert_eq!(asked(&[3, 1, 3]), Some(vec![1, 3]));
}

/// The app in the background shows nothing of what it receives: that is no slow
/// decoder, no step is taken however long it lasts, and the status says so.
#[test]
fn an_app_in_the_background_is_not_a_slow_decoder() {
    let source = "NOWHERE (Nothing)";
    let video = OnSurface::default();
    *video.0.lock_ok() = Decoder {
        surface: true,
        one_in: 1,
        ..Default::default()
    };
    let mut run = Run::new(
        config(),
        Box::new(video.clone()),
        Box::new(NoAudio),
        Default::default(),
    );
    run.screen.set_feed(source);
    let input = Input::open(InputConfig::new(source)).unwrap();
    let mut now = Instant::now();
    run.rx = Some(Rx::new(Feed::Lan(input), source.into(), (None, None), now));
    let mut n = 0;
    let mut play = |run: &mut Run, seconds: u64| {
        for _ in 0..seconds {
            now += Duration::from_secs(1);
            run.screen.surface(run.video.has_surface(), now);
            for _ in 0..60 {
                run.handle(picture(n));
                n += 1;
            }
            run.shown();
            run.status(now);
        }
        (run.screen.state(), run.learned.map(|l| l.0))
    };
    assert_eq!(play(&mut run, 40), (State::Playing, None));
    video.0.lock_ok().surface = false;
    assert_eq!(play(&mut run, 120), (State::Hidden, None));
    let said = run.last_status.as_ref().map(|(_, s)| (s.state, s.showing));
    assert_eq!(said, Some((State::Hidden, Showing::Black)));
    // Shown again: playing, and judged from there.
    video.0.lock_ok().surface = true;
    assert_eq!(play(&mut run, 40), (State::Playing, None));
    // (One that shows half of what it is given does step down.)
    video.0.lock_ok().one_in = 2;
    let (state, step) = play(&mut run, 40);
    assert_eq!(state, State::Playing);
    assert!(step.is_some());
}

/// A decoder gone silent is a feed lost until its next picture, and no slow decoder.
#[test]
fn a_silent_decoder_is_said_and_plays_again() {
    let source = "NOWHERE (Nothing)";
    let video = OnSurface::default();
    *video.0.lock_ok() = Decoder {
        surface: true,
        one_in: 1,
        ..Default::default()
    };
    let mut run = Run::new(
        config(),
        Box::new(video.clone()),
        Box::new(NoAudio),
        Default::default(),
    );
    run.screen.set_feed(source);
    let input = Input::open(InputConfig::new(source)).unwrap();
    let feed = Feed::Lan(input);
    run.rx = Some(Rx::new(feed, source.into(), (None, None), Instant::now()));
    run.handle(picture(0));
    run.shown();
    assert_eq!(run.screen.state(), State::Playing);
    video.0.lock_ok().silent = true;
    run.shown();
    assert_eq!(run.screen.state(), State::Lost);
    assert_eq!(run.learned, None);
    run.handle(picture(60));
    run.shown();
    assert_eq!(run.screen.state(), State::Playing);
}

#[test]
fn the_sites_decode_limit_wins_over_the_apps() {
    let p = player();
    let settings = idn_display_proto::proto::Settings {
        decode_limit: "1080p60".into(),
        ..Default::default()
    };
    p.send(ToChild::Settings { settings });
    let s = until(&p, |o| {
        matches!(o, Out::Screen(FromChild::Status { status })
            if status.stats.decode_limit.as_ref().is_some_and(|d| d.why == "site"))
    });
    let Some(Out::Screen(FromChild::Status { status })) = s else {
        panic!("no status with the site's limit")
    };
    assert_eq!(status.stats.decode_limit.unwrap().limit, "1080p60");
}

#[test]
fn identify_and_thumbnail_go_to_the_app() {
    let p = player();
    p.send(ToChild::Identify {
        lines: vec!["1".into(), "Lobby".into()],
        seconds: 5.0,
    });
    assert!(
        until(
            &p,
            |o| matches!(o, Out::App(AppEvent::Identify { seconds, .. }) if *seconds == 5.0)
        )
        .is_some()
    );
    p.send(ToChild::Thumbnail { id: 7, width: 320 });
    assert!(
        until(&p, |o| matches!(
            o,
            Out::App(AppEvent::Thumbnail { id: 7, width: 320 })
        ))
        .is_some()
    );
}

#[test]
fn a_feed_that_is_not_there_is_connecting() {
    let p = player();
    p.send(ToChild::Feed {
        source: "NOWHERE (Nothing)".into(),
    });
    let s = until(
        &p,
        |o| matches!(o, Out::Screen(FromChild::Status { status }) if status.state != State::Idle),
    );
    let Some(Out::Screen(FromChild::Status { status })) = s else {
        panic!("no status")
    };
    assert!(matches!(status.state, State::Connecting | State::Lost));
}
