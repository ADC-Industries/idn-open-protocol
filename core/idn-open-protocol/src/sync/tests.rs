use super::*;

/// What is kept of the session, by its fields' own names in these tests.
impl std::ops::Deref for Receiver {
    type Target = Peer;

    fn deref(&self) -> &Peer {
        &self.peer
    }
}

/// What a receiver says it needs, worked out at this moment.
impl Receiver {
    fn need_ms(&self) -> Option<f64> {
        self.need().all
    }

    fn delay_ms(&self) -> f64 {
        self.delay_by(self.need_ms())
    }

    fn stats(&self) -> SyncStats {
        self.stats_by(self.need())
    }
}

fn video() -> InputEvent {
    InputEvent::Log("frame".into())
}

/// A media event the presentation instant is put on (an audio block: building one
/// needs no picture; `schedule`'s `video` flag decides how it is treated).
fn media() -> InputEvent {
    InputEvent::Audio(crate::input::AudioIn::new(
        crate::media::AudioHeader {
            fourcc: crate::media::AudioHeader::FOWT,
            samples: 0,
            channels: 0,
            sample_rate: 48_000,
            timecode: 0,
            timestamp: 0,
            metadata: None,
            account: None,
        },
        Vec::new(),
        "test",
        Instant::now(),
    ))
}

fn presented(e: &InputEvent) -> (Option<Instant>, Option<i64>) {
    match e {
        InputEvent::Audio(a) => (a.present_at, a.present_site_us),
        InputEvent::Video(v) => (v.present_at, v.present_site_us),
        _ => (None, None),
    }
}

fn system_clocked(delay: SyncDelay, lead: Duration) -> Receiver {
    let mut r = Receiver::new(SyncConfig {
        clock: SyncClock::System,
        ..SyncConfig::new("g", delay).with_lead(lead)
    });
    r.set_peer(true);
    r
}

#[test]
fn present_at_is_the_scheduled_instant() {
    let mut r = system_clocked(SyncDelay::Millis(100), Duration::ZERO);
    let now_ts = wall_us() * 10;
    assert!(
        r.schedule(media(), true, now_ts, Some((30, 1)), 0, Instant::now())
            .is_none()
    );
    let due = r.next_due().unwrap();
    std::thread::sleep(due.saturating_duration_since(Instant::now()) + Duration::from_millis(2));
    let out = r.due();
    assert_eq!(out.len(), 1);
    let (at, site) = presented(&out[0]);
    assert_eq!(
        at,
        Some(due),
        "no lead: handed over at its presentation instant"
    );
    // On the stamping clock: the timestamp plus the delay.
    assert_eq!(site, Some(now_ts / 10 + 100_000));
}

#[test]
fn a_compressed_picture_is_timed_but_never_held_or_dropped() {
    let mut r = system_clocked(SyncDelay::Millis(100), Duration::ZERO);
    let now_ts = wall_us() * 10;
    let before = Instant::now();
    let (at, site) = r.when(now_ts, None, Some((30, 1)), before);
    assert_eq!(site, now_ts / 10 + 100_000, "the timestamp plus the delay");
    let ahead = at.saturating_duration_since(before);
    assert!(ahead > Duration::from_millis(80) && ahead <= Duration::from_millis(110));
    assert!(r.next_due().is_none(), "nothing held");
    // A second late: timed in the past and counted late, still handed back.
    let late_ts = (wall_us() - 1_000_000) * 10;
    let (at, _) = r.when(late_ts, None, Some((30, 1)), Instant::now());
    assert!(at < Instant::now());
    assert_eq!(r.stats().late, 1);
}

#[test]
fn a_decode_allowance_counts_in_the_need() {
    let need = |allow: u64| {
        let mut r = Receiver::new(SyncConfig {
            clock: SyncClock::System,
            ..SyncConfig::new("g", SyncDelay::Auto)
                .with_decode_allowance(Duration::from_millis(allow))
        });
        r.settle = Duration::ZERO;
        r.set_peer(true);
        for _ in 0..10 {
            r.when(wall_us() * 10, None, Some((30, 1)), Instant::now());
        }
        r.need_ms().unwrap_or(0.0)
    };
    let (plain, allowed) = (need(0), need(100));
    assert!(allowed - plain > 90.0, "{plain} {allowed}");
}

#[test]
fn an_audio_lead_hands_sound_over_early_with_its_instant() {
    let mut r = Receiver::new(SyncConfig {
        clock: SyncClock::System,
        ..SyncConfig::new("g", SyncDelay::Millis(300)).with_audio_lead(Duration::from_millis(200))
    });
    r.set_peer(true);
    let now_ts = wall_us() * 10;
    let before = Instant::now();
    assert!(
        r.schedule(media(), false, now_ts, None, 0, before)
            .is_none()
    );
    let due = r.next_due().unwrap();
    // Handed over about 100 ms from now (300 − 200), carrying the real instant.
    let ahead = due.saturating_duration_since(before);
    assert!(
        ahead > Duration::from_millis(60) && ahead < Duration::from_millis(130),
        "{ahead:?}"
    );
    std::thread::sleep(due.saturating_duration_since(Instant::now()) + Duration::from_millis(2));
    let out = r.due();
    let (at, _) = presented(&out[0]);
    let at = at.unwrap().saturating_duration_since(before);
    assert!(
        at > Duration::from_millis(260) && at < Duration::from_millis(330),
        "{at:?}"
    );
}

#[test]
fn a_lead_hands_over_early_with_the_real_instant() {
    // A lead long enough that a loaded machine's late wake-up still comes before the
    // presentation instant.
    let lead = Duration::from_millis(200);
    let mut r = system_clocked(SyncDelay::Millis(300), lead);
    let now_ts = wall_us() * 10;
    let before = Instant::now();
    assert!(
        r.schedule(media(), true, now_ts, Some((30, 1)), 0, before)
            .is_none()
    );
    let hand_over = r.next_due().unwrap();
    let wait = hand_over.duration_since(before);
    assert!(
        wait > Duration::from_millis(30) && wait <= Duration::from_millis(110),
        "{wait:?}"
    );
    std::thread::sleep(
        hand_over.saturating_duration_since(Instant::now()) + Duration::from_millis(2),
    );
    let out = r.due();
    assert_eq!(out.len(), 1);
    let (at, site) = presented(&out[0]);
    assert_eq!(
        at,
        Some(hand_over + lead),
        "carries the presentation instant"
    );
    assert!(at.unwrap() > Instant::now(), "handed over before it");
    assert_eq!(site, Some(now_ts / 10 + 300_000));
    // A lead longer than the wait: handed over at once, still with its instant.
    let mut r = system_clocked(SyncDelay::Millis(200), Duration::from_millis(500));
    let e = r
        .schedule(
            media(),
            true,
            wall_us() * 10,
            Some((30, 1)),
            0,
            Instant::now(),
        )
        .expect("handed over at once");
    assert!(presented(&e).0.unwrap() > Instant::now());
}

#[test]
fn the_lead_is_for_pictures_only() {
    // Audio is held until its instant even with a lead, and still carries it.
    let mut r = system_clocked(SyncDelay::Millis(200), Duration::from_millis(500));
    let now_ts = wall_us() * 10;
    let before = Instant::now();
    assert!(
        r.schedule(media(), false, now_ts, None, 0, before)
            .is_none()
    );
    let due = r.next_due().unwrap();
    assert!(due.duration_since(before) > Duration::from_millis(100));
    std::thread::sleep(due.saturating_duration_since(Instant::now()) + Duration::from_millis(2));
    let out = r.due();
    assert_eq!(out.len(), 1);
    assert_eq!(presented(&out[0]), (Some(due), Some(now_ts / 10 + 200_000)));
}

#[test]
fn a_picture_handed_over_at_once_comes_after_the_due_ones() {
    // Frame A is held for its hand-over; frame B, scheduled after A's hand-over time
    // (decoded slowly) with the lead, goes out at once: A goes first.
    let lead = Duration::from_millis(300);
    let mut r = system_clocked(SyncDelay::Millis(400), lead);
    let a_ts = wall_us() * 10;
    assert!(
        r.schedule(media(), true, a_ts, Some((30, 1)), 0, Instant::now())
            .is_none()
    );
    let a_hand_over = r.next_due().unwrap();
    std::thread::sleep(
        a_hand_over.saturating_duration_since(Instant::now()) + Duration::from_millis(50),
    );
    // B a frame (33 ms) after A: its hand-over has passed too, its instant hasn't.
    let b_ts = a_ts + 333_333;
    let b = r
        .schedule(media(), true, b_ts, Some((30, 1)), 0, Instant::now())
        .expect("B is handed over at once");
    let first = r.take_flushed();
    assert_eq!(first.len(), 1, "A comes before B");
    assert!(r.next_due().is_none());
    let (a_at, b_at) = (presented(&first[0]).0.unwrap(), presented(&b).0.unwrap());
    assert!(a_at < b_at);
}

#[test]
fn late_frames_are_judged_by_the_real_instant() {
    // A 100 ms delay with a 500 ms lead: a picture 50 ms before its instant is handed
    // over at once; one 50 ms after it is still late, and dropped.
    let mut r = system_clocked(SyncDelay::Millis(100), Duration::from_millis(500));
    let now_ts = wall_us() * 10;
    let on_time = now_ts - 500_000;
    assert!(
        r.schedule(media(), true, on_time, Some((30, 1)), 0, Instant::now())
            .is_some()
    );
    let late = now_ts - 1_500_000;
    assert!(
        r.schedule(media(), true, late, Some((30, 1)), 0, Instant::now())
            .is_none()
    );
    assert!(r.next_due().is_none());
    assert_eq!(r.stats().late, 1);
    // Late audio is handed over (never dropped) with the instant it was due.
    let e = r
        .schedule(media(), false, late, None, 0, Instant::now())
        .expect("audio is shown");
    let (at, site) = presented(&e);
    assert!(at.unwrap() < Instant::now());
    assert_eq!(site, Some(late / 10 + 100_000));
}

#[test]
fn unclocked_frames_carry_their_instant_and_flushed_ones_come_first() {
    let mut r = Receiver::new(SyncConfig::new("g", SyncDelay::Frames(3)));
    let arrived = Instant::now();
    assert!(
        r.schedule(media(), true, 0, Some((25, 1)), 0, arrived)
            .is_none()
    );
    let due = r.next_due().unwrap();
    assert_eq!(due, arrived + Duration::from_millis(120));
    // Clocked from here on: a clock step lets the held one go first, both due now.
    r.cfg.clock = SyncClock::System;
    r.set_peer(true);
    let step = wall_us() * 10 + 36_000_000_000;
    let e = r
        .schedule(media(), true, step, Some((25, 1)), 0, Instant::now())
        .expect("a step is shown at once");
    let flushed = r.take_flushed();
    assert_eq!(flushed.len(), 1);
    let (f_at, e_at) = (presented(&flushed[0]).0.unwrap(), presented(&e).0.unwrap());
    assert!(f_at <= e_at && e_at <= Instant::now());
}

#[test]
fn unsynced_media_has_no_instant() {
    // Built outside sync (every input without `InputConfig::sync`): nothing set.
    assert_eq!(presented(&media()), (None, None));
}

#[test]
fn the_offset_ignores_slow_samples() {
    let mut r = Receiver::new(SyncConfig::new("g", SyncDelay::Frames(3)));
    for id in 0..12 {
        r.ping_sent(id);
    }
    // Fast samples say +5 ms; three slow ones (long round trips) say otherwise.
    let sent = |r: &Receiver, id: u64| r.pings.iter().find(|p| p.0 == id).unwrap().1;
    for id in 0..9 {
        let s = sent(&r, id);
        r.pong(id, 400, s + 200 + 5_000);
    }
    for id in 9..12 {
        let s = sent(&r, id);
        r.pong(id, 80_000, s + 40_000 + 60_000);
    }
    let (o, spread) = r.offset().unwrap();
    assert!((o - 5_000).abs() < 50, "{o}");
    assert!(spread < 100, "{spread}");
}

/// A clocked receiver (100 ms, offset measured) whose measurement says the sender is
/// a second ahead: deliberately wrong for a sender on this machine's site clock.
fn measured_a_second_off() -> Receiver {
    let mut r = Receiver::new(SyncConfig::new("g", SyncDelay::Millis(100)));
    r.set_peer(true);
    r.ping_sent(1);
    let sent = r.pings[0].1;
    r.pong(1, 400, sent + 200 + 1_000_000);
    assert_eq!(r.offset().map(|o| o.0), Some(1_000_000));
    r
}

#[test]
fn a_picture_on_our_grandmaster_is_timed_on_site_time_not_the_measured_offset() {
    crate::node::clock::set_test("00-1d-00-00-00-00-5e-01");
    let mut r = measured_a_second_off();
    let ours = crate::ext::clock_metadata("00-1d-00-00-00-00-5e-01");
    let now_ts = wall_us() * 10;
    // Site time from our grandmaster: offset zero, the timestamp plus the delay.
    let (_, site) = r.when(now_ts, Some(&ours), Some((30, 1)), Instant::now());
    assert_eq!(site, now_ts / 10 + 100_000);
    let st = r.stats();
    assert!(st.site_clock);
    assert_eq!(st.offset_us, Some(1_000_000), "the measurement is kept");
    // No tag: the measured offset, as before.
    let measured = now_ts / 10 - 1_000_000 + 100_000;
    let (_, site) = r.when(now_ts, None, Some((30, 1)), Instant::now());
    assert_eq!(site, measured);
    assert!(!r.stats().site_clock);
    // Another grandmaster's site time: the measured offset too.
    let other = crate::ext::clock_metadata("00-1d-00-00-00-00-5e-02");
    let (_, site) = r.when(now_ts, Some(&other), Some((30, 1)), Instant::now());
    assert_eq!(site, measured);
    assert!(!r.stats().site_clock);
    // Our site clock not usable: the tag counts for nothing.
    crate::node::clock::forget_here();
    let (_, site) = r.when(now_ts, Some(&ours), Some((30, 1)), Instant::now());
    assert_eq!(site, measured);
    assert!(!r.stats().site_clock);
}

#[test]
fn a_tagged_block_is_timed_before_any_offset_is_measured() {
    crate::node::clock::set_test("00-1d-00-00-00-00-5e-03");
    let mut r = Receiver::new(SyncConfig::new("g", SyncDelay::Millis(100)));
    r.set_peer(true);
    let now_ts = wall_us() * 10;
    // Tagged (with the channel list, as a block sent with a picture is): held until
    // the timestamp plus the delay, though no ping has been answered.
    let mut block = media();
    if let InputEvent::Audio(a) = &mut block {
        let ours = crate::ext::clock_metadata("00-1d-00-00-00-00-5e-03");
        a.header.metadata =
            crate::ext::join_metadata(Some(crate::ext::channels_metadata(&[0], 2)), Some(&ours));
    }
    assert!(
        r.schedule(block, false, now_ts, None, 0, Instant::now())
            .is_none()
    );
    let held = &r.held.peek().expect("held").event;
    assert_eq!(presented(held).1, Some(now_ts / 10 + 100_000));
    assert!(r.stats().site_clock);
    assert_eq!(r.stats().offset_us, None, "nothing measured");
    // No tag and nothing measured: the delay from arrival, as before.
    r.held.clear();
    let arrived = Instant::now() - Duration::from_millis(50);
    assert!(
        r.schedule(media(), false, now_ts, None, 0, arrived)
            .is_none()
    );
    assert_eq!(r.next_due(), Some(arrived + Duration::from_millis(100)));
    assert!(!r.stats().site_clock);
    crate::node::clock::forget_here();
}

#[test]
fn frames_are_held_until_their_time_and_late_ones_dropped() {
    let mut r = Receiver::new(SyncConfig {
        clock: SyncClock::System,
        ..SyncConfig::new("g", SyncDelay::Millis(100))
    });
    r.set_peer(true);
    let now_ts = wall_us() * 10;
    // Stamped now: shown 100 ms from now.
    assert!(
        r.schedule(video(), true, now_ts, Some((30, 1)), 0, Instant::now())
            .is_none()
    );
    let due = r.next_due().unwrap();
    let wait = due.duration_since(Instant::now());
    assert!(wait > Duration::from_millis(80) && wait <= Duration::from_millis(100));
    assert!(r.due().is_empty());
    std::thread::sleep(wait + Duration::from_millis(2));
    assert_eq!(r.due().len(), 1);
    // Stamped 150 ms ago: past its time (100 ms delay), dropped and counted.
    let old = now_ts - 1_500_000;
    assert!(
        r.schedule(video(), true, old, Some((30, 1)), 0, Instant::now())
            .is_none()
    );
    assert!(r.next_due().is_none());
    assert_eq!(r.stats().late, 1);
    // An hour off: a clock step, shown at once rather than dropped.
    let step = now_ts + 36_000_000_000;
    assert!(
        r.schedule(video(), true, step, Some((30, 1)), 0, Instant::now())
            .is_some()
    );
}

#[test]
fn fixed_frames_follow_the_source_rate_and_unclocked_waits_from_arrival() {
    let mut r = Receiver::new(SyncConfig::new("g", SyncDelay::Frames(3)));
    let arrived = Instant::now();
    // Not clocked (an NDI source): 3 frames at 25 fps = 120 ms from arrival.
    assert!(
        r.schedule(video(), true, 0, Some((25, 1)), 0, arrived)
            .is_none()
    );
    let wait = r.next_due().unwrap().duration_since(arrived);
    assert_eq!(wait, Duration::from_millis(120));
    assert_eq!(r.stats().mode, "unclocked");
}

/// A receiver without credentials moves no group that has one with them, and a group of its
/// kind only so far.
#[test]
fn a_receiver_without_credentials_holds_nobody_back() {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let w = Arc::new(Mutex::new(
        TcpStream::connect(l.local_addr().unwrap()).unwrap(),
    ));
    let (display, stranger) = (member_id(), member_id());
    let group = format!("open-{display}");
    let delay = || {
        REGISTRY.lock_ok().as_ref().unwrap().groups[&group]
            .delay_ms
            .unwrap()
    };
    report(stranger, false, &group, Some(2000.0), 0.0, 33.3, w.clone());
    tick();
    assert_eq!(delay(), max_open_need_ms());
    report(display, true, &group, Some(80.0), 80.0, 33.3, w.clone());
    tick();
    assert_eq!(delay(), 80.0, "at once: the one that set it no longer does");
    report(stranger, false, &group, Some(2000.0), 0.0, 33.3, w);
    tick();
    assert_eq!(delay(), 80.0);
    leave(display);
    leave(stranger);
}

#[test]
fn the_group_delay_rises_at_once_and_falls_slowly() {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let w = Arc::new(Mutex::new(
        TcpStream::connect(l.local_addr().unwrap()).unwrap(),
    ));
    let (a, b, other) = (member_id(), member_id(), member_id());
    let group = format!("test-{a}");
    report(a, true, &group, Some(80.0), 80.0, 33.3, w.clone());
    report(b, true, &group, Some(120.0), 80.0, 33.3, w.clone());
    report(
        other,
        true,
        "elsewhere",
        Some(900.0),
        900.0,
        33.3,
        w.clone(),
    );
    tick();
    let delay = |g: &str| {
        REGISTRY.lock_ok().as_ref().unwrap().groups[g]
            .delay_ms
            .unwrap()
    };
    assert_eq!(delay(&group), 120.0, "the largest need of the group");
    assert_eq!(delay("elsewhere"), 900.0, "groups are independent");
    // The slow display improves: no change before 30 s.
    report(b, true, &group, Some(60.0), 120.0, 33.3, w.clone());
    tick();
    assert_eq!(delay(&group), 120.0);
    // After 30 s: a frame period down (more than a quarter of the way).
    {
        let mut reg = REGISTRY.lock_ok();
        let g = reg.as_mut().unwrap().groups.get_mut(&group).unwrap();
        g.asked = Some(Instant::now() - fall_after());
    }
    tick();
    assert!((delay(&group) - 86.7).abs() < 0.1, "{}", delay(&group));
    // A larger need raises it at once.
    report(a, true, &group, Some(200.0), 86.7, 33.3, w);
    tick();
    assert_eq!(delay(&group), 200.0);
    for id in [a, b, other] {
        leave(id);
    }
}

/// A receiver's writer, and floors for one group.
fn floor_kit() -> (Arc<Mutex<TcpStream>>, impl Fn(&str, Option<f64>)) {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let w = TcpStream::connect(l.local_addr().unwrap()).unwrap();
    let floor = |group: &str, ms: Option<f64>| {
        set_site_floors(&ms.map(|ms| (group.to_owned(), ms)).into_iter().collect());
    };
    (Arc::new(Mutex::new(w)), floor)
}

fn group_delay(group: &str) -> Option<f64> {
    REGISTRY.lock_ok().as_ref()?.groups.get(group)?.delay_ms
}

/// As if no need had asked for the group's delay for as long as it is held.
fn long_unchanged(group: &str) {
    let mut reg = REGISTRY.lock_ok();
    let g = reg.as_mut().unwrap().groups.get_mut(group).unwrap();
    g.asked = Some(Instant::now() - fall_after());
}

/// The larger of the floor and the needs is the delay; the floor is followed down at once,
/// and never shows among the needs.
#[test]
fn a_floor_holds_the_group_up() {
    let _one = FLOOR_TESTS.lock_ok();
    let (w, floor) = floor_kit();
    let id = member_id();
    let group = format!("floor-{id}");
    let need = || needs_now().into_iter().find(|(g, _)| *g == group);
    report(id, true, &group, Some(60.0), 60.0, 20.0, w);
    assert_eq!(need(), Some((group.clone(), 60.0)), "before the first tick");
    floor(&group, Some(40.0));
    tick();
    assert_eq!(group_delay(&group), Some(60.0), "a smaller floor");
    floor(&group, Some(100.0));
    tick();
    assert_eq!(group_delay(&group), Some(100.0), "a larger one, at once");
    assert_eq!(need(), Some((group.clone(), 60.0)));
    floor(&group, Some(80.0));
    tick();
    assert_eq!(group_delay(&group), Some(80.0), "down with it at once");
    floor(&group, Some(f64::NAN));
    tick();
    assert_eq!(group_delay(&group), Some(60.0), "not a number: none");
    leave(id);
    assert_eq!(need(), None);
    floor(&group, None);
}

/// What the Node is told comes down slowly, as the delay of one program does: the floor
/// made of it takes every program of the group down by the same steps.
#[test]
fn the_need_told_comes_down_slowly() {
    let _one = FLOOR_TESTS.lock_ok();
    let (w, floor) = floor_kit();
    let id = member_id();
    let group = format!("slow-{id}");
    let need = || needs_now().into_iter().find(|(g, _)| *g == group);
    report(id, true, &group, Some(100.0), 60.0, 20.0, w.clone());
    tick();
    // (The Node's answer: this program's own need.)
    floor(&group, Some(100.0));
    report(id, true, &group, Some(60.0), 60.0, 20.0, w);
    tick();
    assert_eq!(need(), Some((group.clone(), 100.0)), "not down at once");
    long_unchanged(&group);
    tick();
    assert_eq!(need(), Some((group.clone(), 80.0)), "a frame at a time");
    assert_eq!(group_delay(&group), Some(100.0), "until the floor follows");
    floor(&group, Some(80.0));
    tick();
    assert_eq!(group_delay(&group), Some(80.0));
    leave(id);
    floor(&group, None);
}

/// A display that set the delay says that it needs nothing after all (a source's wrong clock
/// had looked like lateness): the group is at the largest need left at the next look, not half
/// a minute later. So it is where two had taken the same for lateness, once both have said so.
#[test]
fn a_need_taken_back_is_not_held() {
    let _one = FLOOR_TESTS.lock_ok();
    let (w, _) = floor_kit();
    let (a, b) = (member_id(), member_id());
    let group = format!("back-{a}");
    let say = |id: u64, need: Option<f64>| {
        report(id, true, &group, need, 40.0, 20.0, w.clone());
    };
    say(a, Some(34.0));
    say(b, Some(330.0));
    tick();
    assert_eq!(group_delay(&group), Some(330.0));
    say(b, None);
    tick();
    assert_eq!(group_delay(&group), Some(34.0));
    for first in [a, b] {
        let other = a + b - first;
        say(a, Some(330.0));
        say(b, Some(330.0));
        tick();
        assert_eq!(group_delay(&group), Some(330.0));
        say(first, None);
        tick();
        assert_eq!(group_delay(&group), Some(330.0), "the other still says so");
        say(other, None);
        tick();
        say(first, Some(34.0));
        say(other, Some(36.0));
        tick();
        assert_eq!(group_delay(&group), Some(36.0));
    }
    for id in [a, b] {
        leave(id);
    }
}

/// A need that was none is taken back at once, by a report without one; the next report comes
/// when it is due.
#[test]
fn a_need_that_was_none_is_taken_back_at_once() {
    let mut r = Receiver::new(SyncConfig::new("g", SyncDelay::Auto));
    r.set_peer(true);
    assert!(r.report(Instant::now()).is_none(), "not due");
    r.forget_lateness();
    assert!(r.report(Instant::now()).is_none(), "nothing to take back");
    for _ in 0..5 {
        r.peer.lateness.push_back((Instant::now(), 296.0));
    }
    assert!(r.need_ms().is_some_and(|ms| ms > 296.0));
    r.forget_lateness();
    let said = r.report(Instant::now()).expect("at once");
    assert!(!said.contains("need_ms"), "{said}");
    assert!(r.report(Instant::now()).is_none(), "once");
}

/// A group whose receivers have said no need yet is told its floor.
#[test]
fn a_group_with_only_a_floor_uses_it() {
    let _one = FLOOR_TESTS.lock_ok();
    let (w, floor) = floor_kit();
    let id = member_id();
    let group = format!("only-{id}");
    report(id, true, &group, None, 60.0, 20.0, w);
    tick();
    assert_eq!(group_delay(&group), None);
    floor(&group, Some(90.0));
    tick();
    assert_eq!(group_delay(&group), Some(90.0));
    assert!(needs_now().iter().all(|(g, _)| *g != group));
    leave(id);
    floor(&group, None);
}

/// The receiver that set the delay leaves: what the Node is told falls at once, and the
/// delay with the floor, once the Node took the receiver out of it.
#[test]
fn a_setter_that_leaves_does_not_stay_in_the_floor() {
    let _one = FLOOR_TESTS.lock_ok();
    let (w, floor) = floor_kit();
    let (a, b) = (member_id(), member_id());
    let group = format!("left-{a}");
    let need = || needs_now().into_iter().find(|(g, _)| *g == group);
    report(a, true, &group, Some(40.0), 40.0, 20.0, w.clone());
    report(b, true, &group, Some(300.0), 40.0, 20.0, w);
    tick();
    floor(&group, Some(300.0));
    tick();
    assert_eq!(group_delay(&group), Some(300.0));
    leave(b);
    tick();
    assert_eq!(need(), Some((group.clone(), 40.0)), "told at once");
    assert_eq!(group_delay(&group), Some(300.0), "the floor still has it");
    floor(&group, Some(100.0));
    tick();
    assert_eq!(
        group_delay(&group),
        Some(100.0),
        "another program's need left"
    );
    floor(&group, Some(40.0));
    tick();
    assert_eq!(group_delay(&group), Some(40.0));
    leave(a);
    floor(&group, None);
}

/// One receiver's huge need counts as 2 s at most, and when it leaves the group's
/// delay falls back at once (not 10 s, then hours to recover).
#[test]
fn a_rogue_need_is_capped_and_forgotten_when_it_leaves() {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let w = Arc::new(Mutex::new(
        TcpStream::connect(l.local_addr().unwrap()).unwrap(),
    ));
    let (a, b, rogue) = (member_id(), member_id(), member_id());
    let group = format!("rogue-{a}");
    let delay = |g: &str| {
        REGISTRY.lock_ok().as_ref().unwrap().groups[g]
            .delay_ms
            .unwrap()
    };
    report(a, true, &group, Some(40.0), 40.0, 33.3, w.clone());
    report(b, true, &group, Some(36.0), 40.0, 33.3, w.clone());
    tick();
    assert_eq!(delay(&group), 40.0);
    report(rogue, true, &group, Some(1e300), 1e300, 33.3, w.clone());
    tick();
    assert_eq!(
        delay(&group),
        max_need_ms(),
        "held to the cap (2 s by default)"
    );
    // The cap is configurable: a fresh group with a lowered cap holds to it at once
    // (an increase applies immediately, unlike a decrease).
    set_max_need_ms(1000.0);
    let g2 = format!("cfg-{rogue}");
    let c = member_id();
    report(c, true, &g2, Some(1e300), 1e300, 33.3, w.clone());
    tick();
    assert_eq!(delay(&g2), 1000.0, "held to the configured cap");
    set_max_need_ms(5e9); // beyond the ceiling → clamped
    assert_eq!(max_need_ms(), MAX_DELAY_MS);
    set_max_need_ms(2000.0); // restore the default (other tests use tiny needs)
    leave(c);
    leave(rogue);
    tick();
    assert_eq!(delay(&group), 40.0, "back at once, not a frame per 30 s");
    // An honest member's need falling still steps down slowly.
    report(a, true, &group, Some(20.0), 40.0, 33.3, w.clone());
    tick();
    assert_eq!(delay(&group), 40.0);
    for id in [a, b] {
        leave(id);
    }
}

/// A receiver's absurd figures (or a source's absurd frame rate) are held to sense:
/// nothing panics, nothing waits for ages.
#[test]
fn absurd_figures_are_held_to_sense() {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let w = Arc::new(Mutex::new(
        TcpStream::connect(l.local_addr().unwrap()).unwrap(),
    ));
    let id = member_id();
    report(
        id,
        true,
        "absurd",
        Some(f64::INFINITY),
        f64::INFINITY,
        f64::NAN,
        w.clone(),
    );
    assert_eq!(member_delay(id), Some(Duration::ZERO));
    report(id, true, "absurd", Some(1e300), 1e300, 1e300, w);
    assert_eq!(member_delay(id), Some(Duration::from_secs(10)));
    tick();
    leave(id);
    // 1/4e9 fps, three frames: three seconds at most.
    let mut r = Receiver::new(SyncConfig::new("g", SyncDelay::Frames(3)));
    let arrived = Instant::now();
    assert!(
        r.schedule(video(), true, 0, Some((1, u32::MAX)), 0, arrived)
            .is_none()
    );
    assert!(r.next_due().unwrap().duration_since(arrived) <= Duration::from_secs(3));
}

/// The lateness of one source's pictures says nothing of the next one's: forgotten, the need
/// is measured anew; what is held is still shown.
#[test]
fn another_source_starts_without_the_last_ones_lateness() {
    let mut r = system_clocked(SyncDelay::Auto, Duration::ZERO);
    r.settle = Duration::ZERO;
    let late = |r: &mut Receiver, ms: i64| {
        let ts = (wall_us() - ms * 1000) * 10;
        r.when(ts, None, Some((50, 1)), Instant::now());
    };
    for _ in 0..10 {
        late(&mut r, 300);
    }
    assert!(r.need_ms().unwrap() >= 300.0);
    let now_ts = wall_us() * 10;
    let held = r.schedule(video(), true, now_ts, Some((50, 1)), 0, Instant::now());
    assert!(held.is_none());
    r.forget_lateness();
    assert_eq!(r.need_ms(), None);
    assert!(r.next_due().is_some(), "still shown at its moment");
    for _ in 0..10 {
        late(&mut r, 5);
    }
    assert!(r.need_ms().unwrap() < 200.0, "{:?}", r.need_ms());
}

/// A receiver whose writer is stuck (it doesn't read) holds up neither the others of its
/// group nor the clock of the announcements; let go, it is told the newest delay.
#[test]
fn a_stuck_receiver_holds_up_no_one_elses_delay() {
    let pair = || {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let ours = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (theirs, _) = l.accept().unwrap();
        theirs
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        (Arc::new(Mutex::new(ours)), theirs)
    };
    // What a receiver reads until it is told `delay`.
    let told = |s: &mut TcpStream, delay: &str| {
        let limits = crate::frame::Limits::default();
        loop {
            match crate::frame::read_frame(s, &limits) {
                Ok(Some(f)) if f.text_payload().is_ok_and(|t| t.contains(delay)) => return true,
                Ok(Some(_)) => {}
                _ => return false,
            }
        }
    };
    let ((stuck, mut stuck_end), (fine, mut fine_end)) = (pair(), pair());
    // (The lower id: announced to first.)
    let (a, b) = (member_id(), member_id());
    let group = format!("stuck-{a}");
    let held = stuck.lock_ok();
    report(a, true, &group, Some(70.0), 70.0, 20.0, stuck.clone());
    report(b, true, &group, Some(60.0), 60.0, 20.0, fine.clone());
    tick();
    assert!(told(&mut fine_end, "delay_ms=\"70.0\""));
    report(b, true, &group, Some(90.0), 70.0, 20.0, fine.clone());
    tick();
    assert!(told(&mut fine_end, "delay_ms=\"90.0\""));
    drop(held);
    assert!(told(&mut stuck_end, "delay_ms=\"90.0\""));
    leave(a);
    leave(b);
}

/// The moment of what is presented, case by case: on time, just due, late, at the edges of
/// a clock step, the second field of a pair, and without the sender's clock.
#[test]
fn the_moment_follows_the_timestamp_or_the_arrival() {
    let (now, now_wall) = (Instant::now(), 1_700_000_000_000_000_i64);
    let us = |v: i64| {
        let d = Duration::from_micros(v.unsigned_abs());
        if v >= 0 { now + d } else { now - d }
    };
    let timed = |stamped: i64, field_id: u32| Timed {
        timestamp: (now_wall + stamped) * 10,
        metadata: None,
        frame_rate: Some((25, 1)),
        field_id,
        received: now,
        lateness: None,
        length_us: 0,
    };
    let clocked = || system_clocked(SyncDelay::Millis(100), Duration::from_millis(500));
    // Stamped so many microseconds from now, with a delay of 100 ms (the lead changes
    // nothing here): presented when, and how so.
    for (stamped, at, due) in [
        (0, 100_000, Due::In(100_000)),
        (-100_000, 0, Due::In(0)),
        (-150_000, -50_000, Due::In(-50_000)),
        (2_000_000, 2_100_000, Due::In(2_100_000)),
        (2_000_001, 0, Due::Step),
        (-2_200_000, -2_100_000, Due::In(-2_100_000)),
        (-2_200_001, 0, Due::Step),
    ] {
        let m = clocked().moment(&timed(stamped, 0), now, now_wall);
        let wall = now_wall + at;
        let at = us(at);
        assert_eq!(m, Moment { at, wall, due }, "stamped {stamped}");
    }
    // Two fields with one timestamp: the second half a frame (20 ms) later; with its own
    // timestamp, at that.
    let mut r = clocked();
    let mut due = |stamped, field| r.moment(&timed(stamped, field), now, now_wall).due;
    assert_eq!(due(0, 1), Due::In(100_000));
    assert_eq!(due(0, 2), Due::In(120_000));
    assert_eq!(due(20_000, 2), Due::In(120_000));
    // The sender's clock not known: the delay from the arrival, whatever the timestamp.
    for (arrived, at) in [(0, 100_000), (-50_000, 50_000), (-150_000, -50_000)] {
        let t = Timed {
            received: us(arrived),
            ..timed(77, 0)
        };
        let mut r = Receiver::new(SyncConfig::new("g", SyncDelay::Millis(100)));
        let m = r.moment(&t, now, now_wall);
        assert_eq!(
            m,
            Moment {
                at: us(at),
                wall: now_wall + at,
                due: Due::FromArrival
            },
            "arrived {arrived}"
        );
    }
}

/// How late pictures were counts in the need, a compressed one's time to the screen with
/// it; sound doesn't count, and a clock step forgets it all.
#[test]
fn only_pictures_count_in_the_need() {
    let (now, now_wall) = (Instant::now(), 1_700_000_000_000_000_i64);
    let mut r = system_clocked(SyncDelay::Millis(100), Duration::ZERO);
    r.settle = Duration::ZERO;
    let mut counted = |stamped: i64, lateness| {
        let t = Timed {
            timestamp: (now_wall + stamped) * 10,
            metadata: None,
            frame_rate: None,
            field_id: 0,
            received: now,
            lateness,
            length_us: 0,
        };
        r.moment(&t, now, now_wall);
        r.lateness.iter().map(|(_, l)| *l).collect::<Vec<f64>>()
    };
    assert_eq!(counted(-30_000, None), [0.0; 0], "sound");
    assert_eq!(counted(-30_000, Some(0.0)), [30.0], "a picture");
    assert_eq!(
        counted(-30_000, Some(12.0)),
        [30.0, 42.0],
        "one still to decode"
    );
    assert_eq!(counted(9_000_000, Some(0.0)), [0.0; 0], "a step");
}

/// A connection's first pictures, late by its start, don't count in the need, and it is said
/// once it settled; one that stays late counts then. Another connection settles anew, and so
/// does another source; one that only moved to the link keeps what it needed meanwhile.
#[test]
fn a_new_connections_first_pictures_dont_count_in_the_need() {
    let (start, start_wall) = (Instant::now(), 1_700_000_000_000_000_i64);
    // 25 pictures a second from `from` ms until `to` ms, each `late` ms late.
    let show = |r: &mut Receiver, from: u64, to: u64, late: i64| {
        for ms in (from..to).step_by(40) {
            let now_wall = start_wall + ms as i64 * 1000;
            let t = Timed {
                timestamp: (now_wall - late * 1000) * 10,
                metadata: None,
                frame_rate: Some((25, 1)),
                field_id: 0,
                received: start,
                lateness: Some(0.0),
                length_us: 0,
            };
            r.moment(&t, start + Duration::from_millis(ms), now_wall);
        }
    };
    let fresh = || {
        let mut r = system_clocked(SyncDelay::Auto, Duration::ZERO);
        r.settle = Duration::from_secs(1);
        r
    };
    let mut r = fresh();
    show(&mut r, 0, 1000, 300);
    assert_eq!(r.need_ms(), None, "its start");
    assert_eq!(r.delay_ms(), 120.0, "three frames meanwhile");
    r.announced("g", 60.0);
    assert_eq!(r.delay_ms(), 60.0, "or the group's delay");
    show(&mut r, 1000, 2000, 10);
    assert_eq!(r.need_ms(), Some(50.0));
    // Truly late: counted.
    let mut late = fresh();
    show(&mut late, 0, 2000, 300);
    assert_eq!(late.need_ms(), Some(340.0));
    // Moved to the link: what it needed goes on, the new connection's start doesn't count.
    r.new_session(true);
    r.set_peer(true);
    show(&mut r, 2000, 3000, 300);
    assert_eq!(r.need_ms(), Some(50.0));
    // Another connection, and another source on it.
    r.new_session(false);
    r.set_peer(true);
    show(&mut r, 3000, 4000, 300);
    assert_eq!(r.need_ms(), None);
    show(&mut r, 4000, 5000, 10);
    assert_eq!(r.need_ms(), Some(50.0));
    r.forget_lateness();
    show(&mut r, 5000, 6000, 300);
    assert_eq!(r.need_ms(), None);
}

/// Lateness counts in the need once it was seen in two separate seconds: not one late
/// picture among a connection's first, nor one stall, also at the turn of a second; the
/// second stall does. With 1, the first does.
#[test]
fn lateness_counts_once_seen_in_two_seconds() {
    let (start, start_wall) = (Instant::now(), 1_700_000_000_000_000_i64);
    // 25 pictures a second from `from` ms until `to` ms, each `late` ms late.
    let show = |r: &mut Receiver, from: u64, to: u64, late: i64| {
        for ms in (from..to).step_by(40) {
            let now_wall = start_wall + ms as i64 * 1000;
            let t = Timed {
                timestamp: (now_wall - late * 1000) * 10,
                metadata: None,
                frame_rate: Some((25, 1)),
                field_id: 0,
                received: start,
                lateness: Some(0.0),
                length_us: 0,
            };
            r.moment(&t, start + Duration::from_millis(ms), now_wall);
        }
    };
    let fresh = |rise| {
        let mut r = system_clocked(SyncDelay::Auto, Duration::ZERO);
        r.settle = Duration::ZERO;
        r.rise = rise;
        r
    };
    let mut r = fresh(2);
    show(&mut r, 0, 200, 10);
    show(&mut r, 200, 240, 400);
    show(&mut r, 240, 600, 10);
    assert_eq!(r.need_ms(), Some(50.0), "one late picture at the start");
    show(&mut r, 600, 3000, 10);
    assert_eq!(r.need_ms(), Some(50.0), "and later");
    let stalled = |rise| {
        let mut r = fresh(rise);
        show(&mut r, 0, 2960, 10);
        show(&mut r, 2960, 3200, 300);
        r
    };
    assert_eq!(stalled(1).need_ms(), Some(340.0));
    let mut r = stalled(2);
    assert_eq!(r.need_ms(), Some(50.0), "one stall");
    show(&mut r, 3200, 4200, 10);
    assert_eq!(r.need_ms(), Some(50.0));
    show(&mut r, 4200, 4320, 300);
    assert_eq!(r.need_ms(), Some(340.0), "late in a second second");
}

/// A group's delay as its members' needs, a look a second: `(id, need)` of those there.
struct Looks {
    g: Group,
    now: Instant,
}

const FRAME_MS: f64 = 1000.0 / 30.0;
const HOLD: Duration = Duration::from_secs(30);

impl Looks {
    /// Raised to 2 s by an outage, over now.
    fn after_an_outage() -> Looks {
        let mut l = Looks {
            g: Group::default(),
            now: Instant::now(),
        };
        assert_eq!(l.look(&[(1, 40.0), (2, 30.0), (3, 35.0)]), 40.0);
        assert_eq!(l.look(&[(1, 2000.0), (2, 30.0), (3, 35.0)]), 2000.0);
        l
    }

    fn look(&mut self, needs: &[(u64, f64)]) -> f64 {
        self.now += Duration::from_secs(1);
        let top = *needs.iter().max_by(|a, b| a.1.total_cmp(&b.1)).unwrap();
        let here = |s| needs.iter().any(|(id, _)| *id == s);
        self.g.follow(top, FRAME_MS, here, self.now, HOLD);
        self.g.own_ms.unwrap()
    }
}

/// A delay an outage raised to the cap is held for the time set, then back within two
/// frames of the need in under two minutes (it took half an hour), never below the need.
#[test]
fn a_delay_raised_by_an_outage_comes_back_in_time() {
    let mut l = Looks::after_an_outage();
    let needs = [(1, 40.0), (2, 30.0), (3, 35.0)];
    for s in 1..30 {
        assert_eq!(l.look(&needs), 2000.0, "held, second {s}");
    }
    let (mut last, mut back) = (2000.0, None);
    for s in 0..120 {
        let d = l.look(&needs);
        assert!(d <= last && d >= 40.0, "second {s}: {last} to {d} ms");
        last = d;
        if d <= 40.0 + 2.0 * FRAME_MS {
            back.get_or_insert(s);
        }
    }
    let back = back.expect("back in two minutes");
    assert!((20..60).contains(&back), "after {back} s");
    assert_eq!(last, 40.0);
    // A need that rises on the way down stops it there, and it is held anew.
    let mut l = Looks::after_an_outage();
    for _ in 0..31 {
        l.look(&needs);
    }
    let more = [(1, 1200.0), (2, 30.0), (3, 35.0)];
    let lowest = (0..60).map(|_| l.look(&more)).fold(f64::MAX, f64::min);
    assert_eq!(lowest, 1200.0);
    assert_eq!(l.look(&needs), 1200.0);
}

/// A member that leaves on the way down doesn't stop it; when it is the one that leads,
/// the delay is at the largest need left at once.
#[test]
fn a_member_that_leaves_does_not_freeze_the_fall() {
    let (mut all, mut less) = (Looks::after_an_outage(), Looks::after_an_outage());
    for s in 0..60 {
        let here = all.look(&[(1, 40.0), (2, 30.0), (3, 35.0)]);
        let left = if s < 35 {
            less.look(&[(1, 40.0), (2, 30.0), (3, 35.0)])
        } else {
            less.look(&[(1, 40.0), (3, 35.0)])
        };
        assert_eq!(here, left, "second {s}");
    }
    let mut l = Looks::after_an_outage();
    for _ in 0..35 {
        l.look(&[(1, 40.0), (2, 30.0), (3, 35.0)]);
    }
    assert_eq!(l.look(&[(2, 30.0), (3, 35.0)]), 35.0);
}

/// A new session starts with nothing of the last one's: neither the sender's clock and the
/// pings that measured it, nor its delay, its fields, or how late its pictures were. One
/// that only moved to the link keeps the last of these.
#[test]
fn a_new_session_starts_without_the_last_ones_clock() {
    let used = || {
        let mut r = Receiver::new(SyncConfig::new("g", SyncDelay::Auto));
        r.set_peer(true);
        r.ping_sent(1);
        let sent = r.pings[0].1;
        r.pong(1, 400, sent + 200);
        r.announced("g", 80.0);
        r.peer.site = true;
        r.peer.marked = true;
        r.peer.trust.doubted = true;
        r.peer.trust.age.note(5, AGE_OVER, Instant::now());
        r.peer.before = Some(0);
        r.peer.set_at = Some(Instant::now());
        r.peer.quick = 3;
        r.peer.stepped = true;
        r.peer.streams[SOUND].carried = 5;
        r.peer.field1_ts = Some(1);
        r.peer.lateness.push_back((Instant::now(), 5.0));
        r.peer.sound.push_back((Instant::now(), 40.0));
        r.peer.asked = Some(Asked::default());
        r.peer.first_timed = Some(Instant::now());
        r
    };
    for same_source in [false, true] {
        let mut r = used();
        r.new_session(same_source);
        let Peer {
            clocked,
            pings,
            samples,
            announced_ms,
            field1_ts,
            marked,
            site,
            trust,
            lateness,
            sound,
            first_timed,
            before,
            set_at,
            quick,
            stepped,
            streams,
            settled,
            asked,
        } = &r.peer;
        assert!(asked.is_none());
        assert!(before.is_none() && set_at.is_none() && settled.is_none() && *quick == 0);
        assert!(!stepped && streams.iter().all(|s| s.carried == 0 && s.last.is_none()));
        assert_eq!(*first_timed, None, "its pictures settle anew");
        assert!(!clocked && !site && pings.is_empty() && samples.is_empty());
        assert!(!marked && trust.age.least == [None, None] && trust.against.is_none());
        assert_eq!(trust.doubted, same_source, "its clock is as it was");
        assert_eq!((*announced_ms, *field1_ts), (None, None));
        assert_eq!(lateness.len(), usize::from(same_source));
        assert_eq!(sound.len(), usize::from(same_source));
    }
}

/// A display that plays sound: 25 pictures a second 10 ms late (it needs 50 ms for them),
/// and sound that is 45 ms old when it comes.
struct Playing {
    r: Receiver,
    start: Instant,
    ms: u64,
}

impl Playing {
    fn new() -> Playing {
        let mut r = system_clocked(SyncDelay::Auto, Duration::ZERO);
        r.settle = Duration::ZERO;
        r.rise = 2;
        Playing {
            r,
            start: Instant::now(),
            ms: 0,
        }
    }

    /// Its card needs `card` ms.
    fn card(&mut self, card: u64, hold_pictures: bool, hold_max: u64) {
        self.r.set_sound(Some(SyncSound {
            card: Duration::from_millis(card),
            hold_pictures,
            hold_max: Duration::from_millis(hold_max),
        }));
    }

    /// Plays for `ms`, the sound (if any) `sound_age` ms old.
    fn play(&mut self, ms: u64, sound_age: Option<i64>) {
        for _ in 0..ms / 40 {
            let now = self.start + Duration::from_millis(self.ms);
            let now_wall = 1_700_000_000_000_000 + self.ms as i64 * 1000;
            let t = Timed {
                timestamp: (now_wall - 10_000) * 10,
                metadata: None,
                frame_rate: Some((25, 1)),
                field_id: 0,
                received: now,
                lateness: Some(0.0),
                length_us: 0,
            };
            self.r.moment(&t, now, now_wall);
            if let Some(age) = sound_age {
                // (On this machine's site clock.)
                self.r.peer.site = true;
                self.r
                    .note_sound((now_wall - age * 1000) * 10, now, now_wall);
            }
            self.ms += 40;
        }
    }

    /// (The need, what the sound needs, what it adds.)
    fn needs(&self) -> (Option<f64>, Option<f64>, Option<f64>) {
        let s = self.r.stats();
        (s.need_ms, s.sound_need_ms, s.sound_adds_ms)
    }
}

/// What a display's sound needs over its pictures is always said, and counts in its need
/// only when asked, up to the limit; sound that stops needs nothing.
#[test]
fn sound_counts_in_the_need_only_when_asked() {
    let mut p = Playing::new();
    p.play(3000, Some(45));
    assert_eq!(p.needs(), (Some(50.0), None, None), "no card");
    p.card(27, false, 60);
    p.play(3000, Some(45));
    assert_eq!(p.needs(), (Some(50.0), Some(72.0), Some(22.0)), "off");
    p.card(27, true, 60);
    assert_eq!(p.needs(), (Some(72.0), Some(72.0), Some(22.0)), "on");
    p.card(27, true, 5);
    assert_eq!(p.needs().0, Some(55.0), "a lower limit");
    p.card(27, false, 60);
    assert_eq!(p.needs().0, Some(50.0), "off again");
    // The sound stops, said or not.
    p.card(27, true, 60);
    p.play(11_000, None);
    assert_eq!(p.needs(), (Some(50.0), None, None));
    p.play(3000, Some(45));
    assert_eq!(p.needs().0, Some(72.0));
    p.r.set_sound(None);
    assert_eq!(p.needs(), (Some(50.0), None, None));
    // A bad card: the limit.
    p.card(500, true, 60);
    p.play(3000, Some(45));
    assert_eq!(p.needs(), (Some(110.0), Some(545.0), Some(60.0)));
    // A card quicker than the pictures adds nothing.
    let mut p = Playing::new();
    p.card(3, true, 60);
    p.play(3000, Some(5));
    assert_eq!(p.needs(), (Some(50.0), Some(8.0), Some(0.0)));
}

/// Nothing comes for 60 ms, three times, and then all of it: a display whose program stood
/// still needs no longer delay than before, and one whose network did needs it.
#[test]
fn a_display_that_stood_still_needs_no_longer_delay() {
    let need = |program: bool| {
        let mut p = Playing::new();
        let mut k = 0u64;
        for t in 0..9_000u64 {
            let mut stands = [3_000, 5_000, 7_000].iter().map(|s| *s..*s + 60);
            let stands = stands.any(|s| s.contains(&t));
            let now = p.start + Duration::from_millis(t);
            if !(stands && program) {
                p.r.awake(now);
                p.r.sleeps(now, Duration::from_millis(1));
            }
            // (One every 10 ms, 5 ms on its way.)
            while !stands && k * 10 + 5 <= t {
                let wall = |ms: u64| 1_700_000_000_000_000 + ms as i64 * 1000;
                let picture = Timed {
                    timestamp: wall(k * 10) * 10,
                    metadata: None,
                    frame_rate: Some((100, 1)),
                    field_id: 0,
                    received: now,
                    lateness: Some(0.0),
                    length_us: 0,
                };
                p.r.moment(&picture, now, wall(t));
                k += 1;
            }
        }
        p.needs().0.expect("known")
    };
    let own = need(true);
    assert!((14.0..16.0).contains(&own), "its own stop: {own} ms");
    // (The latest of a hundred pictures is not waited for. Of these 900 nine were 60, 50 and
    // 40 ms late, so it is the 30 ms of the next ones, and a picture's length.)
    let network = need(false);
    assert!(
        (39.0..41.0).contains(&network),
        "the network's: {network} ms"
    );
}

/// The same with stops of 40 ms, at 25 pictures a second, for a thread that looks only when
/// a picture comes and when it has slept for as long as it may.
#[test]
fn a_short_stop_is_seen_by_looks_far_apart() {
    let need = |program: bool| {
        let mut p = Playing::new();
        let (mut k, mut look) = (0u64, 0u64);
        for t in 0..9_000u64 {
            let mut stands = [3_000, 5_000, 7_000].iter().map(|s| *s..*s + 40);
            let stands = stands.any(|s| s.contains(&t));
            // (5 ms on its way.)
            let comes = !stands && k * 40 + 5 <= t;
            if (stands && program) || (t < look && !comes) {
                continue;
            }
            let now = p.start + Duration::from_millis(t);
            p.r.awake(now);
            if comes {
                let wall = |ms: u64| 1_700_000_000_000_000 + ms as i64 * 1000;
                let picture = Timed {
                    timestamp: wall(k * 40) * 10,
                    metadata: None,
                    frame_rate: Some((25, 1)),
                    field_id: 0,
                    received: now,
                    lateness: Some(0.0),
                    length_us: 0,
                };
                p.r.moment(&picture, now, wall(t));
                k += 1;
            }
            p.r.sleeps(now, LOOK_SOON);
            look = t + LOOK_SOON.as_millis() as u64;
        }
        p.needs().0.expect("known")
    };
    // (How late they are, and a picture's length.)
    let own = need(true);
    assert!((44.0..46.0).contains(&own), "its own stop: {own} ms");
    let network = need(false);
    assert!(network > 70.0, "the network's: {network} ms");
}

/// One odd second of the sound raises nothing, as of the pictures; a second one does.
#[test]
fn one_late_second_of_sound_raises_nothing() {
    let mut p = Playing::new();
    p.card(27, true, 60);
    p.play(3000, Some(45));
    p.play(240, Some(75));
    p.play(1000, Some(45));
    assert_eq!(p.needs().0, Some(72.0));
    p.play(240, Some(75));
    assert_eq!(p.needs().0, Some(102.0));
}

/// A second of sound in 1500 blocks, each with a look at the figures and at whether a report
/// is due, while no delay is announced: what is needed is worked out a few times, not at each.
#[test]
fn the_need_is_not_worked_out_at_each_block() {
    let mut p = Playing::new();
    p.card(27, true, 60);
    p.play(3000, Some(45));
    let from = p.start + Duration::from_secs(3);
    let (before, mut told) = (p.r.worked_out.get(), 0);
    for n in 0..1500i64 {
        let us = n * 667;
        let now = from + Duration::from_micros(us as u64);
        let now_wall = 1_700_000_003_000_000 + us;
        let t = Timed {
            timestamp: (now_wall - 45_000) * 10,
            metadata: None,
            frame_rate: None,
            field_id: 0,
            received: now,
            lateness: None,
            length_us: 667,
        };
        p.r.moment(&t, now, now_wall);
        // (On this machine's site clock.)
        p.r.peer.site = true;
        p.r.note_sound(t.timestamp, now, now_wall);
        p.r.report(now);
        p.r.peer.site = false;
        told += usize::from(p.r.stats_due(now).is_some());
    }
    assert!(p.r.peer.sound.len() > 1500, "every block counts");
    let worked_out = p.r.worked_out.get() - before;
    assert!((1..=5).contains(&worked_out), "{worked_out} times");
    assert!((1..=5).contains(&told), "told {told} times");
}

/// What is needed is the same kept for a while as worked out at once: no older than the time
/// it is kept for, and anew as soon as it is taken back or the sound is played another way.
#[test]
fn a_need_kept_is_the_one_worked_out() {
    let mut p = Playing::new();
    p.card(27, true, 60);
    let mut worked_out = VecDeque::new();
    for n in 0..200 {
        // (Later and later, and in time again.)
        p.play(40, Some(45 + n % 90));
        let now = p.start + Duration::from_millis(p.ms);
        worked_out.push_back((now, p.r.need()));
        while now.duration_since(worked_out[0].0) >= NEED_EVERY {
            worked_out.pop_front();
        }
        let kept = p.r.need_at(now);
        assert!(worked_out.iter().any(|w| w.1 == kept), "{n}: {kept:?}");
    }
    let now = p.start + Duration::from_millis(p.ms) + NEED_EVERY;
    assert_eq!(p.r.need_at(now), p.r.need());
    assert!(p.r.need().all.is_some_and(|ms| ms > 50.0));
    assert!(p.r.stats_due(now).is_some() && p.r.stats_due(now).is_none());
    p.card(27, false, 60);
    assert_eq!(p.r.need_at(now).all, Some(50.0));
    assert!(p.r.stats_due(now).is_some(), "at once");
    p.r.forget_lateness();
    assert_eq!(p.r.need_at(now), Need::default());
    let said = p.r.report(now).expect("at once");
    assert!(!said.contains("need_ms"), "{said}");
    assert!(p.r.stats_due(now).is_some_and(|s| s.need_ms.is_none()));
    p.r.announced("g", 80.0);
    assert!(p.r.stats_due(now).is_some_and(|s| s.delay_ms == 80.0));
}

/// The lateness that counts, by putting all of it in order.
fn reached_in_order(late: &VecDeque<(Instant, f64)>, rise: usize) -> f64 {
    let mut v: Vec<f64> = late.iter().map(|(_, l)| *l).collect();
    v.sort_by(f64::total_cmp);
    let p99 = v[((v.len() - 1) as f64 * 0.99).round() as usize];
    let seconds = |level: f64| {
        let (mut n, mut from) = (0, None::<Instant>);
        for (at, _) in late.iter().filter(|(_, l)| *l >= level) {
            if from.is_none_or(|f| at.duration_since(f) >= Duration::from_secs(1)) {
                from = Some(*at);
                n += 1;
            }
        }
        n
    };
    let often = v.iter().rev().copied().find(|l| seconds(*l) >= rise);
    let seen = often.unwrap_or(v[v.len() / 2]);
    p99.min(seen).max(0.0)
}

/// The lateness that counts is the same with nothing put in order where that isn't needed:
/// over short and long stretches, one stall or several, spread out or not.
#[test]
fn the_lateness_that_counts_is_the_one_by_order() {
    let start = Instant::now();
    for blocks in [5u64, 60, 700] {
        for apart in [3u64, 14] {
            for stalls in [0u64, 1, 2, 5] {
                let late: VecDeque<(Instant, f64)> = (0..blocks)
                    .map(|n| {
                        let stalled = stalls > 0 && n % (blocks / stalls) < blocks / 40 + 1;
                        let ms = (n * 7919 % 101) as f64 / 10.0 - 2.0;
                        let more = if stalled { 50.0 + (n % 13) as f64 } else { 0.0 };
                        (start + Duration::from_millis(n * apart), ms + more)
                    })
                    .collect();
                for rise in [1, 2, 3] {
                    let what = format!("{blocks} {apart} ms apart, {stalls} stalls, {rise}");
                    let want = Some(reached_in_order(&late, rise));
                    assert_eq!(reached(&late, rise), want, "{what}");
                }
            }
        }
    }
}

/// The delay made from the sound's need doesn't raise that need: with one card it is there
/// in one step and stays. Off again, the group comes down as from any need.
#[test]
fn the_sounds_need_settles_in_one_step() {
    let mut p = Playing::new();
    p.card(27, false, 60);
    p.play(3000, Some(45));
    let mut l = Looks {
        g: Group::default(),
        now: Instant::now(),
    };
    let mut round = |p: &mut Playing| {
        let delay = l.look(&[(1, p.r.need_ms().unwrap()), (2, 40.0)]);
        p.r.announced("g", delay);
        p.play(1000, Some(45));
        assert_eq!(p.r.delay_ms(), delay);
        delay
    };
    assert_eq!(round(&mut p), 50.0);
    p.card(27, true, 60);
    for s in 0..60 {
        assert_eq!(round(&mut p), 72.0, "second {s}");
    }
    p.card(27, false, 60);
    for s in 1..30 {
        assert_eq!(round(&mut p), 72.0, "held, second {s}");
    }
    let last = (0..10).fold(0.0, |_, _| round(&mut p));
    assert_eq!(last, 50.0);
}

/// Sound the pictures wait for is handed over as early as its card needs, and keeps its
/// order when that begins while blocks are held.
#[test]
fn sound_the_pictures_wait_for_is_handed_over_in_time_for_its_card() {
    let gm = "00-1d-00-00-00-00-5e-04";
    crate::node::clock::set_test(gm);
    let mut r = Receiver::new(
        SyncConfig::new("g", SyncDelay::Millis(500)).with_audio_lead(Duration::from_millis(40)),
    );
    r.set_peer(true);
    let first = wall_us() * 10;
    // A block stamped `ms` after the first; when the newest held is handed over, after the
    // first one's timestamp.
    let block = |r: &mut Receiver, ms: i64| {
        let mut b = media();
        if let InputEvent::Audio(a) = &mut b {
            a.header.metadata = Some(crate::ext::clock_metadata(gm));
        }
        let ts = first + ms * 10_000;
        assert!(
            r.schedule(b, false, ts, None, 0, Instant::now()).is_none(),
            "held"
        );
        let at = r.held.iter().max_by_key(|h| h.seq).unwrap();
        let (moment, site) = presented(&at.event);
        assert_eq!(site, Some(ts / 10 + 500_000), "its moment stays");
        let lead = moment.unwrap().duration_since(at.at).as_millis() as i64;
        (ms + 500 - lead, lead)
    };
    assert_eq!(block(&mut r, 0).1, 40);
    let sound = |hold_pictures| {
        Some(SyncSound {
            card: Duration::from_millis(70),
            hold_pictures,
            hold_max: Duration::from_millis(60),
        })
    };
    r.set_sound(sound(false));
    assert_eq!(block(&mut r, 10).1, 40, "off: as set");
    r.set_sound(sound(true));
    // 70 ms before its moment would be 20 ms before the block ahead of it.
    let (at, lead) = block(&mut r, 20);
    assert!((468..=472).contains(&at) && lead < 55, "{at} {lead}");
    assert_eq!(block(&mut r, 60).1, 70);
    let order: Vec<_> = std::iter::from_fn(|| r.held.pop()).map(|h| h.seq).collect();
    assert!(order.is_sorted(), "{order:?}");
    crate::node::clock::forget_here();
}

/// The start of the pretend time, in microseconds since 1970.
const WALL_US: i64 = 1_700_000_000_000_000;

/// One display of [`Wall`]. Times in microseconds.
struct Display {
    r: Receiver,
    /// How long a picture and an answer take to it.
    way: i64,
    /// How far ahead of the true time its own clock is.
    clock: i64,
}

/// Two displays of one group at one sender that names their site clock, on pretend time:
/// 30 pictures a second, a ping and a look at the group's delay each second. A picture is
/// 8 ms in the decoder.
struct Wall {
    mark: String,
    displays: Vec<Display>,
    group: Looks,
    /// The most a need counts for, ms.
    cap: f64,
    start: Instant,
    at: i64,
    ping: u64,
    /// How long before a picture leaves the sender it was stamped.
    held: i64,
}

/// When a picture was shown on each display after it left the sender, in microseconds;
/// `None`: it was dropped.
type Shown = Vec<Option<i64>>;
/// A clock by its name, with how far off it is at a time.
type Wrong = (&'static str, fn(i64) -> i64);

const PERIOD_US: i64 = 33_333;

/// A limit so high that no clock is ever found wrong.
const EVERY_MARK_BELIEVED: SyncTrust = SyncTrust {
    early_most: Duration::MAX,
    early_for: Duration::from_millis(250),
    late_for: Duration::from_secs(1),
    right_for: Duration::from_secs(10),
};

impl Wall {
    /// `gm`: a grandmaster of the test's own.
    fn new(gm: &str, cap: f64, trust: SyncTrust) -> Wall {
        crate::node::clock::set_test(gm);
        let display = |way| {
            let mut r = Receiver::new(SyncConfig::new("g", SyncDelay::Auto).with_trust(trust));
            r.settle = Duration::from_secs(1);
            r.rise = 2;
            r.set_peer(true);
            Display { r, way, clock: 0 }
        };
        Wall {
            mark: crate::ext::clock_metadata(gm),
            displays: vec![display(5_000), display(45_000)],
            group: Looks {
                g: Group::default(),
                now: Instant::now(),
            },
            cap,
            start: Instant::now(),
            at: 0,
            ping: 0,
            held: 0,
        }
    }

    /// `seconds` of pictures stamped by a clock `stamps` ms ahead of the true time, from a
    /// sender whose own, which answers the pings, is `answers` ms ahead.
    fn run(&mut self, seconds: i64, stamps: i64, answers: i64) -> Vec<Shown> {
        let mut all = Vec::new();
        for n in 0..seconds * 30 {
            let at = self.at;
            self.at += PERIOD_US;
            if n % 30 == 0 {
                self.ping += 1;
                for d in &mut self.displays {
                    d.r.peer.pings.clear();
                    d.r.peer
                        .pings
                        .push_back((self.ping, WALL_US + at + d.clock));
                    let answered = WALL_US + at + d.way + answers * 1000;
                    d.r.pong(self.ping, 2 * d.way, answered);
                }
                let needs: Vec<(u64, f64)> = (0u64..)
                    .zip(&self.displays)
                    .filter_map(|(id, d)| Some((id, d.r.need_ms()?.min(self.cap))))
                    .collect();
                if !needs.is_empty() {
                    let delay = self.group.look(&needs);
                    for d in &mut self.displays {
                        d.r.announced("g", delay);
                    }
                }
            }
            let mut shown = Shown::new();
            for d in &mut self.displays {
                let came = at + d.way;
                let ready = came + 8_000;
                let on = |us: i64| self.start + Duration::from_micros(us as u64);
                let t = Timed {
                    timestamp: (WALL_US + at - self.held + stamps * 1000) * 10,
                    metadata: Some(&self.mark),
                    frame_rate: Some((30, 1)),
                    field_id: 0,
                    received: on(came),
                    lateness: Some(0.0),
                    length_us: 0,
                };
                let m = d.r.moment(&t, on(ready), WALL_US + ready + d.clock);
                shown.push(match m.due {
                    Due::In(wait) if wait <= 0 => None,
                    _ => Some(m.at.duration_since(self.start).as_micros() as i64 - at),
                });
            }
            all.push(shown);
        }
        all
    }

    fn believed(&self) -> Vec<bool> {
        let believed = |d: &Display| d.r.stats().source_clock_off_us.is_none();
        self.displays.iter().map(believed).collect()
    }
}

/// What a wall looks like.
#[derive(Debug, PartialEq)]
enum Looked {
    /// Every picture is shown, on all displays within a frame, at most so many ms after it
    /// left.
    InStep(i64),
    /// Every picture is shown, each display for itself.
    OutOfStep,
    /// None is shown.
    StandsStill,
    /// Some are, some aren't.
    Broken,
}

fn looked(pictures: &[Shown]) -> Looked {
    let shown = || pictures.iter().flatten().flatten().copied();
    let all: usize = pictures.iter().map(Vec::len).sum();
    if shown().count() == 0 {
        return Looked::StandsStill;
    }
    if shown().count() < all {
        return Looked::Broken;
    }
    let apart = |p: &Shown| {
        let (first, last) = (p.iter().flatten().min(), p.iter().flatten().max());
        last.zip(first).map_or(0, |(last, first)| last - first)
    };
    if pictures.iter().any(|p| apart(p) > PERIOD_US) {
        return Looked::OutOfStep;
    }
    Looked::InStep(shown().max().unwrap_or(0) / 1000)
}

/// What a wrong site clock does to a wall that believes it all the same: ahead by a little,
/// it shows all that much later; behind by a little, the group's delay grows by that (this
/// sender's pictures are shown no later for it, their stamps are as much too old); behind by more than a need counts for, the wall
/// stands still; by more than a clock step, either way, each display shows its pictures as
/// they come.
#[test]
fn a_wall_that_believes_a_wrong_site_clock_waits_stands_still_or_falls_apart() {
    // (Without credentials, and with them.)
    let (open, proven) = (500.0, 2_000.0);
    // (How it looks, and the group's delay, ms.)
    let believed = |ahead: i64, cap: f64| {
        let mut w = Wall::new("00-1d-00-00-00-00-5e-31", cap, EVERY_MARK_BELIEVED);
        w.run(10, ahead, ahead);
        let got = looked(&w.run(10, ahead, ahead));
        (got, w.displays[0].r.delay_ms())
    };
    for (ahead, cap, shown, delay) in [
        (-300, open, 0, 300.0),
        (-300, proven, 0, 300.0),
        (-1_000, proven, 0, 1_000.0),
        (300, open, 300, 0.0),
        (1_000, open, 1_000, 0.0),
    ] {
        let (got, is) = believed(ahead, cap);
        assert!(
            matches!(got, Looked::InStep(ms) if (shown..shown + 150).contains(&ms)),
            "{ahead} ms, {cap}: {got:?}"
        );
        assert!((delay..delay + 150.0).contains(&is), "{ahead} ms: {is}");
    }
    assert_eq!(believed(-1_000, open).0, Looked::StandsStill);
    assert_eq!(believed(-2_100, proven).0, Looked::StandsStill);
    for ahead in [-10_000, -4_000, 4_000, 10_000] {
        for cap in [open, proven] {
            assert_eq!(
                believed(ahead, cap).0,
                Looked::OutOfStep,
                "{ahead} ms, {cap}"
            );
        }
    }
    crate::node::clock::forget_here();
}

/// The same errors with the rule as it is set: every display finds the clock wrong, the pictures go
/// on, on all displays at one moment, and the error isn't in the delay.
#[test]
fn a_wall_goes_on_in_step_when_its_sources_site_clock_is_wrong() {
    for ahead in [
        -10_000, -4_000, -2_100, -1_000, -300, 300, 1_000, 4_000, 10_000,
    ] {
        for cap in [500.0, 2_000.0] {
            let trust = SyncTrust::default();
            let mut w = Wall::new("00-1d-00-00-00-00-5e-32", cap, trust);
            w.run(4, ahead, ahead);
            let got = looked(&w.run(20, ahead, ahead));
            assert!(
                matches!(got, Looked::InStep(ms) if ms < 150),
                "{ahead} ms, {cap}: {got:?}"
            );
            for d in &w.displays {
                let s = d.r.stats();
                assert!(s.delay_ms < 150.0, "{ahead} ms: {}", s.delay_ms);
                assert_eq!(s.source_clock_off_us, Some(ahead * 1000));
                assert!(!s.site_clock);
            }
        }
    }
    crate::node::clock::forget_here();
}

/// One display's own clock is wrong, the sender's is right: that display alone finds them
/// apart, and shows its pictures with the others.
#[test]
fn a_display_whose_own_clock_is_wrong_is_in_step_with_the_others() {
    for clock in [-4_000, -300, 300, 4_000] {
        let trust = SyncTrust::default();
        let mut w = Wall::new("00-1d-00-00-00-00-5e-33", 500.0, trust);
        w.displays[0].clock = clock * 1000;
        w.run(4, 0, 0);
        let got = looked(&w.run(20, 0, 0));
        assert!(
            matches!(got, Looked::InStep(ms) if ms < 150),
            "{clock} ms: {got:?}"
        );
        assert_eq!(w.believed(), [false, true], "{clock} ms");
    }
    crate::node::clock::forget_here();
}

/// Pictures another machine stamped by the right clock, passed on 30 ms later by one whose
/// own is wrong: the answers say nothing of their stamps, and the mark goes on being
/// believed.
#[test]
fn pictures_passed_on_are_not_timed_by_the_clock_of_who_passes_them_on() {
    for answers in [-10_000, -1_000, -300, 300, 1_000, 10_000] {
        let trust = SyncTrust::default();
        let mut w = Wall::new("00-1d-00-00-00-00-5e-34", 500.0, trust);
        w.held = 30_000;
        w.run(4, 0, answers);
        let got = looked(&w.run(20, 0, answers));
        assert!(
            matches!(got, Looked::InStep(ms) if ms < 150),
            "{answers} ms: {got:?}"
        );
        assert_eq!(w.believed(), [true, true], "{answers} ms");
    }
    crate::node::clock::forget_here();
}

/// A clock that was wrong is believed again once it was right for 10 s, not at each short
/// while it is, and nothing is seen of the change.
#[test]
fn a_source_is_believed_again_only_after_a_quiet_time() {
    let trust = SyncTrust::default();
    let mut w = Wall::new("00-1d-00-00-00-00-5e-35", 500.0, trust);
    w.run(4, 0, 0);
    assert_eq!(w.believed(), [true, true]);
    w.run(6, -300, -300);
    assert_eq!(w.believed(), [false, false]);
    for _ in 0..4 {
        w.run(8, 0, 0);
        assert_eq!(w.believed(), [false, false]);
        w.run(4, -300, -300);
        assert_eq!(w.believed(), [false, false]);
    }
    let looks_right = |w: &Wall| {
        let looks = |d: &Display| d.r.stats().source_clock_looks_right;
        w.displays.iter().map(looks).collect::<Vec<_>>()
    };
    assert_eq!(looks_right(&w), [false, false]);
    // Set right for good: the new clock is known after three answers. It looks right from
    // then on, and is watched.
    w.run(4, 0, 0);
    assert_eq!(looks_right(&w), [true, true]);
    let got = looked(&w.run(16, 0, 0));
    assert!(matches!(got, Looked::InStep(_)), "{got:?}");
    assert_eq!(w.believed(), [true, true]);
    assert_eq!(
        looks_right(&w),
        [false, false],
        "believed: nothing to watch"
    );
    crate::node::clock::forget_here();
}

/// The error is put right after half a minute, ahead or behind, a little or a second: the
/// group's delay stays what it was in every second after that, and from the second one on the
/// wall is in step. (What the clock was off by was taken for lateness, and held for half a
/// minute.)
#[test]
fn a_corrected_clock_leaves_nothing_in_the_groups_delay() {
    for ahead in [-1_000, -300, 300, 1_000] {
        for cap in [500.0, 2_000.0] {
            let trust = SyncTrust::default();
            let mut w = Wall::new("00-1d-00-00-00-00-5e-3b", cap, trust);
            w.run(30, ahead, ahead);
            for second in 0..40 {
                let got = looked(&w.run(1, 0, 0));
                for d in &w.displays {
                    let is = d.r.delay_ms();
                    assert!(is < 150.0, "{ahead} ms, {cap}, second {second}: {is} ms");
                }
                assert!(
                    second < 2 || matches!(got, Looked::InStep(ms) if ms < 150),
                    "{ahead} ms, {cap}, second {second}: {got:?}"
                );
            }
        }
    }
    crate::node::clock::forget_here();
}

/// An error no larger than what the measurement can err by is no proof: a long way there
/// and back, or one limit set high.
#[test]
fn an_offset_the_measurement_can_err_by_changes_nothing() {
    let trust = SyncTrust::default();
    let mut w = Wall::new("00-1d-00-00-00-00-5e-36", 500.0, trust);
    // 60 ms behind: more than 20 + 5 ms, less than 20 + 45 ms.
    w.run(6, -60, -60);
    assert_eq!(w.believed(), [false, true]);
    let mut w = Wall::new("00-1d-00-00-00-00-5e-36", 500.0, EVERY_MARK_BELIEVED);
    w.run(6, -1_000, -1_000);
    assert_eq!(w.believed(), [true, true]);
    crate::node::clock::forget_here();
}

/// What is held moves with the offset in use, as what follows it does, so nothing overtakes
/// it; but not what was stamped before the source's clock was set.
#[test]
fn what_is_held_moves_with_the_clock() {
    let mut r = Receiver::new(SyncConfig::new("g", SyncDelay::Millis(500)));
    r.set_peer(true);
    r.peer.samples.push_back((0, 0));
    let now_ts = wall_us() * 10;
    for k in 0..2 {
        let ts = now_ts + k * 400_000;
        let held = r.schedule(media(), true, ts, Some((25, 1)), 0, Instant::now());
        assert!(held.is_none());
    }
    let due = r.next_due().unwrap();
    r.peer.samples[0].1 = 300_000;
    r.settle_held();
    assert_eq!(r.next_due(), Some(due - Duration::from_millis(300)));
    let first = &r.held.peek().unwrap().event;
    assert_eq!(
        presented(first),
        (
            Some(due - Duration::from_millis(300)),
            Some(now_ts / 10 + 200_000)
        )
    );
    assert_eq!(r.held.len(), 2);
    r.change_held(|h| h.fixed = true);
    r.peer.samples[0].1 = 0;
    r.settle_held();
    assert_eq!(r.next_due(), Some(due - Duration::from_millis(300)));
}

/// What a source in [`Corrected`] does, by the time in microseconds.
struct Source {
    /// Its pictures and sound name the displays' site clock.
    mark: Option<String>,
    /// How far ahead its stamps are, and its clock as it answers pings, in microseconds.
    stamps: fn(i64) -> i64,
    answers: fn(i64) -> i64,
    /// Nothing gets through in this stretch: it all comes at its end.
    stall: std::ops::Range<i64>,
    /// How much later than by the way alone something comes, and whether it is lost: by how
    /// far the display is away, the stream, and when it was taken.
    late: fn(i64, usize, i64) -> i64,
    lost: fn(i64, usize, i64) -> bool,
    /// How much later an answer comes: by how far away, and when it was given.
    slow: fn(i64, i64) -> i64,
}

/// One whose clock is right, and nothing late or lost.
impl Default for Source {
    fn default() -> Source {
        Source {
            mark: None,
            stamps: |_| 0,
            answers: |_| 0,
            stall: 0..0,
            late: |_, _, _| 0,
            lost: |_, _, _| false,
            slow: |_, _| 0,
        }
    }
}

/// A display of [`Corrected`], and what it showed and played: which one, and when.
struct Screen {
    r: Receiver,
    way: i64,
    next_ping: i64,
    /// Answers on their way: when they come, the ping, its round trip, and the clock they
    /// tell.
    answers: VecDeque<(i64, u64, i64, i64)>,
    given: [Vec<(i64, i64)>; 2],
}

/// Two displays with a fixed delay of 100 ms at one source, on pretend time and to the
/// millisecond: 30 pictures a second and sound in blocks of 10 ms, held here and handed over
/// at their moments, and pings as often as the receiver asks for them.
struct Corrected {
    screens: Vec<Screen>,
    /// When the first millisecond is.
    start: Instant,
}

const DELAY_US: i64 = 100_000;
const SOUND_US: i64 = 10_000;

impl Corrected {
    /// Runs it for `seconds`.
    fn run(source: &Source, seconds: i64) -> Corrected {
        let start = Instant::now();
        let on = |us: i64| start + Duration::from_micros(us as u64);
        let screen = |way| {
            let cfg = SyncConfig::new("g", SyncDelay::Millis(100));
            let mut r = Receiver::new(cfg.with_trust(SyncTrust::default()));
            r.set_peer(true);
            Screen {
                r,
                way,
                next_ping: 0,
                answers: VecDeque::new(),
                given: Default::default(),
            }
        };
        let mut screens = vec![screen(5_000), screen(45_000)];
        for d in &mut screens {
            let way = d.way;
            let comes = |taken: i64, stream: usize| {
                let at = taken + way + (source.late)(way, stream, taken);
                if source.stall.contains(&at) {
                    source.stall.end
                } else {
                    at
                }
            };
            let (mut next, mut pings) = ([0i64; 2], 0);
            for ms in 0..seconds * 1000 {
                let now = ms * 1000;
                let wall = WALL_US + now;
                let every = if d.r.ping_soon() { 200_000 } else { 1_000_000 };
                if now + 1_000_000 >= d.next_ping + every {
                    d.next_ping = now + 1_000_000;
                    pings += 1;
                    d.r.ping_sent_at(pings, wall);
                    let there = now + d.way;
                    let tells = WALL_US + there + (source.answers)(there);
                    let trip = 2 * way + (source.slow)(way, there);
                    d.answers.push_back((now + trip, pings, trip, tells));
                }
                while d.answers.front().is_some_and(|a| a.0 <= now) {
                    let (_, id, trip, tells) = d.answers.pop_front().expect("one");
                    d.r.pong(id, trip, tells);
                }
                let mut out = d.r.due_at(on(now));
                for (stream, every) in [(PICTURES, PERIOD_US), (SOUND, SOUND_US)] {
                    loop {
                        let k = next[stream];
                        let at = k * every;
                        let lost = (source.lost)(way, stream, at);
                        if !lost && comes(at, stream) > now {
                            break;
                        }
                        next[stream] += 1;
                        if lost {
                            continue;
                        }
                        let stamped = Stamped {
                            timestamp: (WALL_US + at + (source.stamps)(at)) * 10,
                            frame_rate: (stream == PICTURES).then_some((30, 1)),
                            field_id: 0,
                            received: on(now),
                        };
                        let mut event = media();
                        if let InputEvent::Audio(a) = &mut event {
                            // (Which one it is, and of which stream.)
                            a.header.timecode = k * 2 + stream as i64;
                            a.header.metadata = source.mark.clone();
                            if stream == SOUND {
                                a.channels = vec![vec![0.0; 480]];
                            }
                        }
                        let video = stream == PICTURES;
                        let one = d.r.schedule_at(event, video, &stamped, on(now), wall);
                        out.extend(d.r.take_flushed());
                        out.extend(one);
                    }
                }
                for e in &out {
                    if let InputEvent::Audio(a) = e {
                        let id = a.header.timecode;
                        d.given[(id % 2) as usize].push((id / 2, now));
                    }
                }
            }
        }
        Corrected { screens, start }
    }

    /// All pictures and all sound taken in the seconds `over` are given, each once, in order
    /// and `DELAY_US` after they were taken (so on all displays alike, and the sound with its
    /// pictures).
    fn all_on_time(&self, over: std::ops::Range<i64>, what: &str) {
        for d in &self.screens {
            for (stream, every) in [(PICTURES, PERIOD_US), (SOUND, SOUND_US)] {
                let (from, to) = (over.start * 1_000_000, over.end * 1_000_000);
                let taken = |k: i64| k * every;
                let what = format!("{what}, {} us away, stream {stream}", d.way);
                let given: Vec<_> = (d.given[stream].iter())
                    .filter(|(k, _)| (from..to).contains(&taken(*k)))
                    .collect();
                let due = (0..).skip_while(|k| taken(*k) < from);
                let due = due.take_while(|k| taken(*k) < to);
                assert!(
                    given.iter().map(|g| g.0).eq(due),
                    "{what}: lost, or out of order"
                );
                for (k, at) in given {
                    let off = at - taken(*k) - DELAY_US;
                    assert!(off.abs() <= 3_000, "{what}: {k} is {off} us off");
                }
            }
        }
    }
}

/// A source's clock that was wrong is set right: from the first picture and block stamped by
/// the right one on all are shown and heard at their moments, before any ping is answered.
/// None is dropped, held for what the clock was off by, or overtaken, on either display.
#[test]
fn nothing_is_seen_or_heard_of_a_correction() {
    const SET: i64 = 12_000_000;
    let gm = "00-1d-00-00-00-00-5e-37";
    crate::node::clock::set_test(gm);
    let wrong: [Wrong; 4] = [
        ("1000 ms behind", |at| if at < SET { -1_000_000 } else { 0 }),
        ("1000 ms ahead", |at| if at < SET { 1_000_000 } else { 0 }),
        ("300 ms behind", |at| if at < SET { -300_000 } else { 0 }),
        ("300 ms ahead", |at| if at < SET { 300_000 } else { 0 }),
    ];
    for (what, clock) in wrong {
        let source = Source {
            mark: Some(crate::ext::clock_metadata(gm)),
            stamps: clock,
            answers: clock,
            ..Default::default()
        };
        // The last seconds it is wrong and the first five it is right; then until it is
        // believed again, and after.
        let run = Corrected::run(&source, 26);
        run.all_on_time(10..17, what);
        run.all_on_time(17..25, what);
        for d in &run.screens {
            assert_eq!(d.r.stats().source_clock_off_us, None, "{what}");
            let set = d.r.peer.set_at.expect("seen").duration_since(run.start);
            assert!(
                (12_000..12_100).contains(&set.as_millis()),
                "{what}: {set:?}"
            );
        }
    }
    crate::node::clock::forget_here();
}

/// Stamps that jump by themselves (pictures another machine stamped are passed on) while the
/// pings' answers stay as they were are no set clock: once these are in, they count as they
/// are again.
#[test]
fn stamps_that_jump_alone_are_no_set_clock() {
    let source = Source {
        stamps: |at| if at < 5_000_000 { 0 } else { -50_000 },
        ..Default::default()
    };
    let run = Corrected::run(&source, 10);
    run.all_on_time(2..5, "before");
    for d in &run.screens {
        assert!(d.r.peer.set_at.is_some(), "looked into");
        assert_eq!(
            (d.r.offset_of(PICTURES), d.r.offset_of(SOUND)),
            (Some(0), Some(0))
        );
        let last = d.given[PICTURES].last().expect("some");
        let off = last.1 - last.0 * PERIOD_US - (DELAY_US - 50_000);
        assert!(off.abs() <= 3_000, "{off}");
        assert!(d.given[PICTURES].iter().map(|g| g.0).is_sorted());
    }
}

/// The first pictures and sound wait from their arrival, as the source's clock isn't known yet.
/// Once it is, they go to their own moments, evenly and ahead of what follows them: before, the
/// next picture was shown before the last of them.
#[test]
fn what_waits_from_its_arrival_goes_to_its_moment_once_the_clock_is_known() {
    let mut r = Receiver::new(SyncConfig::new("g", SyncDelay::Millis(100)));
    r.set_peer(true);
    let start = Instant::now();
    let on = |ms: i64| start + Duration::from_millis(ms as u64);
    // Stamped and arrived so many ms after the start.
    let come = |r: &mut Receiver, stream: usize, stamp_ms: i64, ms: i64| {
        let video = stream == PICTURES;
        let stamped = Stamped {
            timestamp: (WALL_US + stamp_ms * 1000) * 10,
            frame_rate: video.then_some((25, 1)),
            field_id: 0,
            received: on(ms),
        };
        let given = r.schedule_at(media(), video, &stamped, on(ms), WALL_US + ms * 1000);
        assert!(given.is_none(), "held");
    };
    let due = |r: &Receiver, stream: usize| {
        let held = r.held.iter().filter(|h| h.stream == stream);
        let mut all: Vec<_> = held.map(|h| (h.seq, (h.at - start).as_millis())).collect();
        all.sort_unstable();
        all.into_iter().map(|(_, at)| at).collect::<Vec<_>>()
    };
    come(&mut r, PICTURES, 0, 45);
    come(&mut r, SOUND, 0, 46);
    come(&mut r, SOUND, 10, 61);
    come(&mut r, PICTURES, 40, 90);
    assert_eq!(due(&r, PICTURES), [145, 190], "from their arrival");
    assert_eq!(due(&r, SOUND), [146, 161], "from their arrival");
    // The answer to a ping of the start: the source's clock is this machine's.
    r.ping_sent_at(1, WALL_US);
    r.pong(1, 90_000, WALL_US + 45_000);
    come(&mut r, PICTURES, 80, 125);
    assert_eq!(due(&r, PICTURES), [100, 140, 180]);
    assert_eq!(due(&r, SOUND), [100, 110]);
    assert_eq!(r.sound_out, Some(on(110)));
}

/// The group's delay falls from 500 to 60 ms while pictures and sound are held: those move with
/// it. No picture comes after a newer one, of those whose moment is past only the newest is
/// shown, and the sound comes in order, all of it. So it is where the sender's clock no longer
/// moves what is held.
#[test]
fn what_is_held_moves_with_a_shorter_delay() {
    for (lead_ms, fixed) in [(0, false), (30, false), (0, true)] {
        let what = format!("lead {lead_ms} ms, fixed: {fixed}");
        let mut r = system_clocked(SyncDelay::Auto, Duration::from_millis(lead_ms));
        r.announced("g", 500.0);
        let start = Instant::now();
        let mut given = [Vec::new(), Vec::new()];
        for ms in 0..600_i64 {
            let now = start + Duration::from_millis(ms as u64);
            if ms == 130 {
                assert!(given.iter().all(Vec::is_empty), "{what}: all held");
                r.announced("g", 60.0);
                r.change_held(|h| h.fixed = fixed);
            }
            let mut out = r.due_at(now);
            // (Each comes 5 ms after it was taken.)
            let taken = ms - 5;
            for (stream, every) in [(PICTURES, 40), (SOUND, 10)] {
                if !(0..400).contains(&taken) || taken % every != 0 {
                    continue;
                }
                let stamped = Stamped {
                    timestamp: (WALL_US + taken * 1000) * 10,
                    frame_rate: (stream == PICTURES).then_some((25, 1)),
                    field_id: 0,
                    received: now,
                };
                let mut event = media();
                if let InputEvent::Audio(a) = &mut event {
                    a.header.timecode = taken * 2 + stream as i64;
                }
                let wall = WALL_US + ms * 1000;
                let one = r.schedule_at(event, stream == PICTURES, &stamped, now, wall);
                out.extend(r.take_flushed());
                out.extend(one);
            }
            for e in &out {
                if let InputEvent::Audio(a) = e {
                    let id = a.header.timecode;
                    given[(id % 2) as usize].push((id / 2, a.present_at));
                }
            }
        }
        let [pictures, sound] = given;
        // (The first two were due 60 and 100 ms after the start, and the delay fell at 130.)
        let shown = pictures.iter().map(|p| p.0);
        assert!(shown.eq((1..10).map(|k| k * 40)), "{what}: {pictures:?}");
        assert!(pictures.is_sorted_by_key(|p| p.1), "{what}: {pictures:?}");
        assert_eq!(r.late, 1, "{what}");
        let heard = sound.iter().map(|s| s.0);
        assert!(heard.eq((0..40).map(|k| k * 10)), "{what}: {sound:?}");
    }
}

/// A picture handed over ahead of its moment may still wait for its refresh as the delay falls:
/// the next one is shown no earlier than it.
#[test]
fn a_picture_is_shown_no_earlier_than_the_one_handed_over_before_it() {
    let mut r = system_clocked(SyncDelay::Auto, Duration::from_millis(60));
    let start = Instant::now();
    let on = |ms: i64| start + Duration::from_millis(ms as u64);
    let come = |r: &mut Receiver, taken: i64| {
        let now = taken + 5;
        let stamped = Stamped {
            timestamp: (WALL_US + taken * 1000) * 10,
            frame_rate: Some((25, 1)),
            field_id: 0,
            received: on(now),
        };
        r.schedule_at(media(), true, &stamped, on(now), WALL_US + now * 1000)
    };
    let moment = Some((Some(on(100)), Some(WALL_US + 100_000)));
    r.announced("g", 100.0);
    assert!(come(&mut r, 0).is_none(), "held");
    assert_eq!(r.due_at(on(40)).first().map(presented), moment);
    // By itself it would be shown 80 ms after the start.
    r.announced("g", 40.0);
    assert_eq!(come(&mut r, 40).as_ref().map(presented), moment);
    // The ones after it are at their own moments again.
    let next = come(&mut r, 80).expect("handed over at once");
    assert_eq!(presented(&next).0, Some(on(120)));
}

/// [`Stream::came`] for a picture that comes `ms` after `start`, `age` ms old, 33 ms before
/// the next one.
fn came(
    s: &mut Stream,
    start: Instant,
    ms: i64,
    age: i64,
    measured: Option<(i64, i64)>,
) -> Option<Jump> {
    let now = start + Duration::from_millis(ms as u64);
    let stamp = (ms - age) * 1000;
    s.came(stamp, 33_000, age * 1000, 20_000, measured, now)
}

/// Pictures that came late for long and are in time again, with some left out on the way (a
/// sender that drops what has piled up), are no set clock; younger than ever, they are.
#[test]
fn a_queue_that_is_dropped_is_no_set_clock() {
    let start = Instant::now();
    let mut s = Stream::default();
    let mut jumped = |ms: i64, age: i64| came(&mut s, start, ms, age, None);
    assert!((0..100).all(|k| jumped(k * 33, 5).is_none()));
    // (Later and later, then what has piled up is gone.)
    assert!((100..200).all(|k| jumped(k * 33, 5 + 3 * (k - 100)).is_none()));
    assert!((200..300).all(|k| jumped(k * 33, 5).is_none()));
    // (300 ms on at one blow, and back.)
    assert_eq!(jumped(300 * 33, -295), Some(Jump::Set(300_000)));
    assert!((301..400).all(|k| jumped(k * 33, -295).is_none()));
    assert_eq!(jumped(400 * 33, 5), Some(Jump::Set(-300_000)));
}

/// A network that stood still for a while, and all that comes late and at once after it, is
/// no set clock.
#[test]
fn a_stall_is_no_set_clock() {
    let source = Source {
        stall: 5_000_000..5_600_000,
        ..Default::default()
    };
    let run = Corrected::run(&source, 10);
    for d in &run.screens {
        assert!(d.r.peer.set_at.is_none());
    }
    run.all_on_time(2..4, "before");
    run.all_on_time(6..9, "after");
}

/// A display that gets everything late from its start, and then in time with some lost at the
/// change, takes that for no set clock, though nothing was ever as young: it stays in step
/// with one that is in time all along. (The late one is the one 45 ms away.)
#[test]
fn what_was_late_from_the_start_and_is_in_time_is_no_set_clock() {
    // What had piled up for 200 ms at the sender is dropped.
    let queue = Source {
        late: |way, _, at| {
            if way > 5_000 && at < 3_000_000 {
                200_000
            } else {
                0
            }
        },
        lost: |way, _, at| way > 5_000 && (2_800_000..3_000_000).contains(&at),
        ..Default::default()
    };
    // The sender gets 45 ms quicker, and three pictures are lost.
    let quicker = Source {
        late: |way, _, at| {
            if way > 5_000 && at < 90_000_000 {
                45_000
            } else {
                0
            }
        },
        lost: |way, _, at| way > 5_000 && (89_900_000..90_000_000).contains(&at),
        ..Default::default()
    };
    // Only the sound is late, by 60 ms, and four blocks are lost.
    let sound = Source {
        late: |way, stream, at| {
            let late = way > 5_000 && stream == SOUND && at < 3_000_000;
            if late { 60_000 } else { 0 }
        },
        lost: |way, stream, at| {
            way > 5_000 && stream == SOUND && (2_960_000..3_000_000).contains(&at)
        },
        ..Default::default()
    };
    for (what, source, change) in [
        ("a dropped queue", queue, 3),
        ("a quicker sender", quicker, 90),
        ("late sound", sound, 3),
    ] {
        let run = Corrected::run(&source, change + 6);
        for d in &run.screens {
            assert!(d.r.peer.set_at.is_none(), "{what}, {} us away", d.way);
            assert_eq!(d.r.stats().offset_us, Some(0), "{what}");
        }
        run.all_on_time(change..change + 5, what);
    }
}

/// The same with the answers to the pings in the queue too: the offset is wrong by half of it,
/// so what comes in time then seems to be here before it was sent, but not by more than such
/// an offset can err by. The pings go out quickly, and it is right within the second.
#[test]
fn a_queue_the_answers_were_in_too_is_no_set_clock() {
    let source = Source {
        late: |way, _, at| {
            if way > 5_000 && at < 3_000_000 {
                200_000
            } else {
                0
            }
        },
        lost: |way, _, at| way > 5_000 && (2_800_000..3_000_000).contains(&at),
        slow: |way, at| {
            if way > 5_000 && at < 3_000_000 {
                200_000
            } else {
                0
            }
        },
        ..Default::default()
    };
    let run = Corrected::run(&source, 10);
    for d in &run.screens {
        assert!(d.r.peer.set_at.is_none(), "{} us away", d.way);
    }
    run.all_on_time(4..9, "after");
}

/// The clock of [`Corrected`]'s source, set by `BY` microseconds after 12 s.
fn set_by<const BY: i64>(at: i64) -> i64 {
    if at < 12_000_000 { 0 } else { BY }
}

/// A clock set by a little over 2 s is followed as one set by less: up to 2 s and twice the
/// delay, short of which nothing else would find one set back.
#[test]
fn a_clock_set_by_just_over_two_seconds_is_followed() {
    let clocks: [Wrong; 5] = [
        ("2.0 s back", set_by::<-2_000_000>),
        ("2.1 s back", set_by::<-2_100_000>),
        ("2.2 s back", set_by::<-2_200_000>),
        ("2.1 s ahead", set_by::<2_100_000>),
        ("2.2 s ahead", set_by::<2_200_000>),
    ];
    for (what, clock) in clocks {
        let source = Source {
            stamps: clock,
            answers: clock,
            ..Default::default()
        };
        Corrected::run(&source, 18).all_on_time(10..17, what);
    }
}

/// A clock set by more is a step: the pings go out quickly for it, so the displays are in
/// step again within the second, and until then no picture or sound is lost.
#[test]
fn after_a_clock_step_the_clock_is_measured_at_once() {
    let clocks: [Wrong; 4] = [
        ("2.3 s back", set_by::<-2_300_000>),
        ("5 s back", set_by::<-5_000_000>),
        ("2.3 s ahead", set_by::<2_300_000>),
        ("5 s ahead", set_by::<5_000_000>),
    ];
    for (what, clock) in clocks {
        let source = Source {
            stamps: clock,
            answers: clock,
            ..Default::default()
        };
        let run = Corrected::run(&source, 18);
        run.all_on_time(10..11, what);
        run.all_on_time(13..17, what);
        for d in &run.screens {
            assert!(!d.r.peer.stepped && !d.r.ping_soon(), "{what}: over");
            for (stream, every) in [(PICTURES, PERIOD_US), (SOUND, SOUND_US)] {
                let mut given: Vec<i64> = d.given[stream].iter().map(|g| g.0).collect();
                given.sort_unstable();
                let all = 0..17_000_000 / every;
                let given = given.into_iter().take_while(|k| all.contains(k));
                assert!(given.eq(all.clone()), "{what}: stream {stream}");
            }
        }
    }
}

/// Stamps that are far off for good (another machine's) don't have the pings go out quickly
/// for ever.
#[test]
fn stamps_far_off_for_good_are_asked_about_once() {
    let source = Source {
        stamps: set_by::<3_600_000_000>,
        ..Default::default()
    };
    for d in &Corrected::run(&source, 18).screens {
        assert!(d.r.peer.stepped && !d.r.ping_soon());
    }
}

/// After a long pause nothing from before it counts. The two clocks have drifted 30 ms apart
/// in 10 minutes: that is no set clock.
#[test]
fn a_long_pause_is_no_set_clock() {
    let start = Instant::now();
    let mut s = Stream::default();
    assert!((0..100).all(|k| came(&mut s, start, k * 33, 5, None).is_none()));
    let after = |k: i64| 600_000 + k * 33;
    assert!((0..100).all(|k| came(&mut s, start, after(k), -25, None).is_none()));
}

/// A clock set while neither pictures nor sound came is known from the pings by the time they
/// go on: what it was set by isn't added to that.
#[test]
fn a_clock_set_during_a_pause_counts_once() {
    let source = Source {
        stamps: |at| if at < 10_000_000 { 0 } else { 300_000 },
        answers: |at| if at < 10_000_000 { 0 } else { 300_000 },
        lost: |_, _, at| (5_000_000..45_000_000).contains(&at),
        ..Default::default()
    };
    let run = Corrected::run(&source, 51);
    for d in &run.screens {
        assert!(d.r.peer.set_at.is_none(), "{} us away", d.way);
    }
    run.all_on_time(45..50, "after the pause");
    // In a pause of 4 s it is set back by 5 s: found already, and not found yet.
    for (offset, jump) in [(-5_000_000, Jump::Perhaps), (0, Jump::Set(-5_000_000))] {
        let start = Instant::now();
        let mut s = Stream::default();
        assert!((0..100).all(|k| came(&mut s, start, k * 33, 5, None).is_none()));
        let measured = Some((offset, 25_000));
        assert_eq!(came(&mut s, start, 7_300, 5_005, measured), Some(jump));
    }
}

/// Two displays of one group on pretend time, 5 and 45 ms away, at a source that names their
/// site clock and is `ahead` ms ahead of it (less than 0: behind) until it is put right after
/// 12.2 s. Set back, it sends nothing until its clock is again where it was. Gives the group's
/// delay in each second, and for each display the pictures it showed: when they were taken and
/// how much later they were shown, in microseconds.
fn put_right(ahead: i64, cap: f64) -> (Vec<f64>, Vec<Vec<(i64, i64)>>) {
    let gm = "00-1d-00-00-00-00-5e-3c";
    crate::node::clock::set_test(gm);
    let mark = crate::ext::clock_metadata(gm);
    let off = |at: i64| if at < PUT_RIGHT { ahead * 1000 } else { 0 };
    let silent = PUT_RIGHT..PUT_RIGHT + ahead * 1000;
    let start = Instant::now();
    let on = |us: i64| start + Duration::from_micros(us as u64);
    let mut screens = [5_000, 45_000].map(|way| {
        let mut r = Receiver::new(SyncConfig::new("g", SyncDelay::Auto));
        r.settle = Duration::from_secs(1);
        r.rise = 2;
        r.set_peer(true);
        Screen {
            r,
            way,
            next_ping: 0,
            answers: VecDeque::new(),
            given: Default::default(),
        }
    });
    let mut group = Looks {
        g: Group::default(),
        now: Instant::now(),
    };
    let (mut next, mut pings, mut delays) = ([0i64; 2], 0, Vec::new());
    for ms in 0..30_000 {
        let now = ms * 1000;
        let wall = WALL_US + now;
        for (d, k) in screens.iter_mut().zip(&mut next) {
            let every = if d.r.ping_soon() { 200_000 } else { 1_000_000 };
            if now + 1_000_000 >= d.next_ping + every {
                d.next_ping = now + 1_000_000;
                pings += 1;
                d.r.ping_sent_at(pings, wall);
                let there = now + d.way;
                let tells = WALL_US + there + off(there);
                d.answers
                    .push_back((now + 2 * d.way, pings, 2 * d.way, tells));
            }
            while d.answers.front().is_some_and(|a| a.0 <= now) {
                let (_, id, trip, tells) = d.answers.pop_front().expect("one");
                d.r.pong(id, trip, tells);
            }
            while *k * PERIOD_US + d.way <= now {
                let at = *k * PERIOD_US;
                *k += 1;
                if silent.contains(&at) {
                    continue;
                }
                let t = Timed {
                    timestamp: (WALL_US + at + off(at)) * 10,
                    metadata: Some(&mark),
                    frame_rate: Some((30, 1)),
                    field_id: 0,
                    received: on(now),
                    lateness: Some(0.0),
                    length_us: 0,
                };
                let m = d.r.moment(&t, on(now), wall);
                if !matches!(m.due, Due::In(wait) if wait <= 0) {
                    let shown = m.at.duration_since(start).as_micros() as i64;
                    d.given[PICTURES].push((at, shown - at));
                }
            }
        }
        if ms % 1000 == 999 {
            let needs: Vec<(u64, f64)> = (0u64..)
                .zip(&screens)
                .filter_map(|(id, d)| Some((id, d.r.need_ms()?.min(cap))))
                .collect();
            if !needs.is_empty() {
                let delay = group.look(&needs);
                for d in &mut screens {
                    d.r.announced("g", delay);
                }
                delays.push(delay);
            }
        }
    }
    crate::node::clock::forget_here();
    let shown = screens.map(|d| d.given.into_iter().next().expect("pictures"));
    (delays, shown.into())
}

/// When the source of [`put_right`] is.
const PUT_RIGHT: i64 = 12_200_000;

/// A source ahead is put right and is silent until its clock is again where it was, so its
/// stamps go on without a jump: the group's delay stays what it was in every second, and a
/// second after the source is back every picture is shown on both displays, by that delay. (All
/// was held for late by what the clock had been ahead by, and the whole group waited that much
/// longer for most of a minute.) One that is behind and put right costs as little.
#[test]
fn a_source_silent_while_its_clock_is_set_back_does_not_raise_the_delay() {
    for ahead in [-1_000, -300, 300, 1_000] {
        for cap in [500.0, 2_000.0] {
            let what = format!("{ahead} ms ahead, {cap}");
            let (delays, shown) = put_right(ahead, cap);
            assert!(delays.len() > 25, "{what}: {delays:?}");
            assert!(delays.iter().all(|d| *d < 150.0), "{what}: {delays:?}");
            let from = PUT_RIGHT + ahead.max(0) * 1000 + 1_000_000;
            for shown in &shown {
                let after: Vec<_> = shown.iter().filter(|(at, _)| *at >= from).collect();
                let taken = |at: &i64| (at / PERIOD_US, at % PERIOD_US);
                let first = taken(&after[0].0).0;
                assert!(first * PERIOD_US < from + PERIOD_US, "{what}: {first}");
                for (n, (at, late)) in (0..).zip(&after) {
                    assert_eq!(taken(at), (first + n, 0), "{what}: none is dropped");
                    assert!((0..150_000).contains(late), "{what}: {at}, {late} us");
                }
            }
        }
    }
}

/// What comes older than before after a silence, with stamps that go on, is asked about, and
/// so is no jump; what comes as old as before after one is nothing at all.
#[test]
fn a_silence_with_stamps_that_go_on_is_asked_about() {
    for (age, found) in [(5, None), (305, Some(Jump::Silence))] {
        let start = Instant::now();
        let mut s = Stream::default();
        assert!((0..100).all(|k| came(&mut s, start, k * 33, 5, None).is_none()));
        assert_eq!(came(&mut s, start, 100 * 33 + 300, age, None), found);
        assert_eq!(s.carried, 0);
    }
}

/// An answer that lies apart from the ones before puts aside what is late until two more are
/// in: agreeing with it they say that nothing was late; else all of it counts. So it does when
/// no answer comes.
#[test]
fn what_is_late_waits_for_the_answers() {
    let asked = || {
        let mut r = Receiver::new(SyncConfig::new("g", SyncDelay::Auto));
        r.set_peer(true);
        r.settle = Duration::ZERO;
        for id in 0..4 {
            answer(&mut r, id, 0);
        }
        assert!(r.peer.asked.is_none());
        answer(&mut r, 4, -300_000);
        assert!(r.peer.asked.is_some() && r.ping_soon());
        r
    };
    let start = Instant::now();
    let late = |r: &mut Receiver, ms: i64| {
        let now = start + Duration::from_millis(ms as u64);
        let t = Timed {
            timestamp: (WALL_US + ms * 1000 - 300_000) * 10,
            metadata: None,
            frame_rate: Some((30, 1)),
            field_id: 0,
            received: now,
            lateness: Some(0.0),
            length_us: 0,
        };
        r.moment(&t, now, WALL_US + ms * 1000);
        r.peer.lateness.len()
    };
    let mut r = asked();
    assert_eq!((late(&mut r, 0), late(&mut r, 33)), (0, 0), "aside");
    answer(&mut r, 5, -300_000);
    answer(&mut r, 6, -300_000);
    assert!(r.peer.asked.is_none() && r.peer.lateness.is_empty());
    assert_eq!(r.offset().map(|o| o.0), Some(-300_000));
    let mut r = asked();
    assert_eq!(late(&mut r, 0), 0, "aside");
    answer(&mut r, 5, 0);
    answer(&mut r, 6, 0);
    assert!(r.peer.asked.is_none());
    assert_eq!(late(&mut r, 33), 2, "late after all");
    let mut r = asked();
    assert_eq!((late(&mut r, 0), late(&mut r, 1_990)), (0, 0), "aside");
    assert_eq!(late(&mut r, 2_010), 3, "no answer came");
}

/// What a display needs at each picture of its first eight seconds: when it was ready, in
/// milliseconds, and the need. The source names the display's site clock and is `behind` ms
/// behind it, its pictures are ready `late` ms after they were taken, and pings are answered
/// each second from `answered` ms on.
fn first_needs(behind: i64, late: i64, answered: Option<i64>) -> Vec<(i64, Option<f64>)> {
    let gm = "00-1d-00-00-00-00-5e-3d";
    crate::node::clock::set_test(gm);
    let mark = crate::ext::clock_metadata(gm);
    let mut r = Receiver::new(SyncConfig::new("g", SyncDelay::Auto));
    r.settle = Duration::from_secs(1);
    r.rise = 2;
    r.set_peer(true);
    let start = Instant::now();
    let mut answers = 0;
    let needs = (0..240)
        .map(|k| {
            let at = k * PERIOD_US;
            let ready = at + late * 1000;
            if answered.is_some_and(|ms| ready >= (ms + answers * 1000) * 1000) {
                r.ping_sent_at(answers as u64, WALL_US + ready);
                let tells = WALL_US + ready + 200 - behind * 1000;
                r.pong(answers as u64, 400, tells);
                answers += 1;
            }
            let now = start + Duration::from_micros(ready as u64);
            let t = Timed {
                timestamp: (WALL_US + at - behind * 1000) * 10,
                metadata: Some(&mark),
                frame_rate: Some((30, 1)),
                field_id: 0,
                received: now,
                lateness: Some(0.0),
                length_us: 0,
            };
            r.moment(&t, now, WALL_US + ready);
            (ready / 1000, r.need_ms())
        })
        .collect();
    crate::node::clock::forget_here();
    needs
}

/// A display that has just begun, at a source that says it is on the site clock and is 300 ms
/// behind it: the first answer comes after its pictures' lateness has begun to count, half a
/// second or two. What the clock is off by is never said to be needed, and once it is known
/// what the pictures need is.
#[test]
fn a_wrong_clock_is_no_need_before_the_first_answer() {
    for answered in [1_500, 3_000] {
        let needs = first_needs(300, 10, Some(answered));
        for (ms, need) in &needs {
            assert!(need.is_none_or(|n| n < 150.0), "{ms} ms: {need:?}");
        }
        assert!(needs.last().is_some_and(|n| n.1.is_some()), "{answered}");
    }
}

/// A source whose clock is right and whose pictures are 200 ms late: that counts, all of it,
/// from the first answer on that says so, and without any after five seconds.
#[test]
fn what_is_late_from_the_start_counts_once_the_clock_is_measured() {
    for (answered, from) in [(Some(1_500), 1_500), (None, 5_200)] {
        for (ms, need) in first_needs(0, 200, answered) {
            let known = need.is_some_and(|n| n >= 200.0);
            assert_eq!(known, ms >= from, "{answered:?}, {ms} ms: {need:?}");
        }
    }
}

/// Ping `id` is answered at once by a clock `off` microseconds ahead.
fn answer(r: &mut Receiver, id: u64, off: i64) {
    r.ping_sent_at(id, WALL_US);
    r.pong(id, 400, WALL_US + 200 + off);
}
