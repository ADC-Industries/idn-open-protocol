use super::*;

/// What is kept of the session, by its fields' own names in these tests.
impl std::ops::Deref for Receiver {
    type Target = Peer;

    fn deref(&self) -> &Peer {
        &self.peer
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
    crate::node::clock::clear_here();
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
    crate::node::clock::clear_here();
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
    // After 30 s: one frame period down at a time.
    {
        let mut reg = REGISTRY.lock_ok();
        let g = reg.as_mut().unwrap().groups.get_mut(&group).unwrap();
        g.changed = Some(Instant::now() - DECREASE_AFTER);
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

/// As if the group's last change were 30 s ago.
fn long_unchanged(group: &str) {
    let mut reg = REGISTRY.lock_ok();
    let g = reg.as_mut().unwrap().groups.get_mut(group).unwrap();
    g.changed = Some(Instant::now() - DECREASE_AFTER);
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
    let mut counted = |stamped: i64, lateness| {
        let t = Timed {
            timestamp: (now_wall + stamped) * 10,
            metadata: None,
            frame_rate: None,
            field_id: 0,
            received: now,
            lateness,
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
        r.peer.field1_ts = Some(1);
        r.peer.lateness.push_back((Instant::now(), 5.0));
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
            site,
            lateness,
        } = &r.peer;
        assert!(!clocked && !site && pings.is_empty() && samples.is_empty());
        assert_eq!((*announced_ms, *field1_ts), (None, None));
        assert_eq!(lateness.len(), usize::from(same_source));
    }
}
