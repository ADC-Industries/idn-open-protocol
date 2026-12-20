use super::*;

fn pkt(seq: u32) -> Vec<u8> {
    seq.to_le_bytes().to_vec()
}

fn seq_of(p: &Pop) -> Option<u32> {
    match p {
        Pop::Play(b) => Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]])),
        _ => None,
    }
}

fn handset(start_ms: u32, max_ms: u32) -> Jitter {
    Jitter::new(start_ms, max_ms, Policy::HANDSET)
}

fn desk(start_ms: u32, max_ms: u32) -> Jitter {
    Jitter::new(start_ms, max_ms, Policy::DESK)
}

#[test]
fn it_starts_at_its_target_and_plays_in_order_whatever_the_arrival_order() {
    let mut j = handset(100, 2000);
    assert_eq!(j.target(), 5);
    for s in [12, 10, 11, 14, 13] {
        j.push(s, pkt(s));
    }
    let got: Vec<_> = (0..5).map(|_| seq_of(&j.pop())).collect();
    assert_eq!(got, [Some(10), Some(11), Some(12), Some(13), Some(14)]);
    // A frame after its turn is dropped, as is one again.
    j.push(11, pkt(11));
    j.push(16, pkt(16));
    j.push(16, pkt(16));
    assert_eq!((j.counters.late, j.counters.duplicates), (1, 1));
    // The same for the desk's policy, below the start waiting.
    let mut j = desk(60, 300);
    assert_eq!(j.target(), 3);
    j.push(12, pkt(12));
    assert_eq!(j.pop(), Pop::Silence, "below the start: waits");
    j.push(10, pkt(10));
    j.push(11, pkt(11));
    let got: Vec<_> = (0..3).map(|_| seq_of(&j.pop())).collect();
    assert_eq!(got, [Some(10), Some(11), Some(12)]);
    j.push(14, pkt(14));
    j.push(13, pkt(13));
    j.push(11, pkt(11));
    j.push(14, pkt(14));
    assert_eq!((j.counters.late, j.counters.duplicates), (1, 1));
    assert_eq!(seq_of(&j.pop()), Some(13));
    assert_eq!(seq_of(&j.pop()), Some(14));
}

#[test]
fn a_short_talk_is_played_after_the_target_s_time() {
    let mut j = handset(200, 2000);
    j.push(1, pkt(1));
    j.push(2, pkt(2));
    for _ in 0..9 {
        assert_eq!(j.pop(), Pop::Silence);
    }
    assert_eq!(seq_of(&j.pop()), Some(1));
    assert_eq!(seq_of(&j.pop()), Some(2));
}

/// [`Gap::Jump`]: a gap is jumped once with the next frame's FEC.
#[test]
fn a_gap_is_jumped_once_with_the_next_frame_s_fec() {
    let mut j = handset(60, 2000);
    for s in [1, 2, 4, 5] {
        j.push(s, pkt(s));
    }
    assert_eq!(seq_of(&j.pop()), Some(1));
    assert_eq!(seq_of(&j.pop()), Some(2));
    assert_eq!(j.pop(), Pop::Lost(Some(pkt(4))));
    assert_eq!(seq_of(&j.pop()), Some(4));
    // Two missing: one concealment, not two (they never come over a reliable link).
    j.push(8, pkt(8));
    assert_eq!(seq_of(&j.pop()), Some(5));
    assert_eq!(j.pop(), Pop::Lost(Some(pkt(8))));
    assert_eq!(seq_of(&j.pop()), Some(8));
    assert_eq!(j.counters.lost, 3);
    assert_eq!(j.target(), 3, "losses don't grow it");
}

/// [`Gap::Conceal`]: a lost frame is concealed in its turn with the next packet's
/// FEC; a long gap is concealed for its time (three 20 ms frames), then play goes on
/// at the next frame here; a frame that comes after its turn was concealed is dropped
/// as late.
#[test]
fn the_desk_conceals_losses_in_their_turn() {
    let mut j = desk(40, 300);
    for s in [1, 2, 4, 5] {
        j.push(s, pkt(s));
    }
    assert_eq!(seq_of(&j.pop()), Some(1));
    assert_eq!(seq_of(&j.pop()), Some(2));
    assert_eq!(j.pop(), Pop::Lost(Some(pkt(4))));
    j.push(3, pkt(3));
    assert_eq!(j.counters.late, 1);
    assert_eq!(seq_of(&j.pop()), Some(4));
    assert_eq!(seq_of(&j.pop()), Some(5));
    j.push(20, pkt(20));
    assert_eq!(j.count(DESK_CONCEAL_MS), 3);
    // The span to 20 counts as waiting: a gap is time to play.
    assert_eq!(j.excess(), 15 - 2);
    assert_eq!(j.pop(), Pop::Lost(None));
    assert_eq!(j.pop(), Pop::Lost(None));
    assert_eq!(j.pop(), Pop::Lost(Some(pkt(20))));
    assert_eq!(seq_of(&j.pop()), Some(20));
    assert_eq!(j.counters.lost, 1 + 14);
    assert_eq!(j.target(), 2, "losses don't grow it");
}

#[test]
fn a_stall_waits_without_moving_on_and_grows_the_target() {
    let mut j = handset(60, 200);
    for s in 0..3 {
        j.push(s, pkt(s));
    }
    for s in 0..3 {
        assert_eq!(seq_of(&j.pop()), Some(s));
    }
    // The link stalls 4 frames; then everything it held comes at once.
    for n in 1..=4 {
        assert_eq!(j.pop(), Pop::Stall(n));
    }
    for s in 3..9 {
        j.push(s, pkt(s));
    }
    assert_eq!(seq_of(&j.pop()), Some(3), "nothing skipped");
    assert_eq!(j.counters.stalls, 1);
    assert_eq!(j.target(), 3 + 4);
    // Another long stall: grown by GROW_MAX_MS at most, and never past the maximum.
    for s in 4..9 {
        assert_eq!(seq_of(&j.pop()), Some(s));
    }
    for _ in 0..20 {
        j.pop();
    }
    j.push(9, pkt(9));
    assert_eq!(seq_of(&j.pop()), Some(9));
    assert_eq!(j.target(), 10, "200 ms at most");
    // Out of a stall with a gap: from the first frame that came.
    j.pop();
    j.push(12, pkt(12));
    assert_eq!(seq_of(&j.pop()), Some(12));
    assert_eq!(j.counters.lost, 2);
}

/// The desk's underrun: the frames that come late play from where it stopped, the
/// target grows by the wait, and steady play brings it back down (sooner than a
/// handset's).
#[test]
fn the_desk_s_underrun_grows_the_target_and_shrinks_back() {
    let mut j = desk(40, 300);
    for s in 0..2 {
        j.push(s, pkt(s));
    }
    assert_eq!(seq_of(&j.pop()), Some(0));
    assert_eq!(seq_of(&j.pop()), Some(1));
    for n in 1..=4 {
        assert_eq!(j.pop(), Pop::Stall(n));
    }
    for s in 2..8 {
        j.push(s, pkt(s));
    }
    assert_eq!(seq_of(&j.pop()), Some(2), "nothing skipped");
    assert_eq!(j.counters.stalls, 1);
    assert_eq!(j.target(), 2 + 4);
    for s in 8..2_008 {
        j.push(s, pkt(s));
        assert!(seq_of(&j.pop()).is_some());
    }
    assert_eq!(j.target(), 2);
}

#[test]
fn a_talk_that_ended_starts_afresh_and_steady_play_shrinks_the_target() {
    let mut j = handset(40, 2000);
    j.push(1, pkt(1));
    j.push(2, pkt(2));
    j.pop();
    j.pop();
    for _ in 0..=50 {
        j.pop();
    }
    assert!(j.idle());
    assert_eq!(j.counters.stalls, 0);
    // The next talk: primed again from its own first frame.
    j.push(100, pkt(100));
    assert_eq!(j.pop(), Pop::Silence);
    assert_eq!(seq_of(&j.pop()), Some(100));
    // Grown by a stall, then steady for a while: back down, not below the start.
    let mut j = handset(40, 2000);
    j.push(0, pkt(0));
    j.push(1, pkt(1));
    j.pop();
    j.pop();
    j.pop();
    j.pop();
    j.pop();
    let mut s = 2;
    j.push(s, pkt(s));
    j.pop();
    assert_eq!(j.target(), 2 + 3);
    for _ in 0..250 * 5 {
        s += 1;
        j.push(s, pkt(s));
        assert!(seq_of(&j.pop()).is_some());
    }
    assert_eq!(j.target(), 2);
    // Grown again, then the talk ends: halfway back.
    let mut j = handset(40, 2000);
    j.push(0, pkt(0));
    j.pop();
    j.pop();
    for _ in 0..5 {
        j.pop();
    }
    j.push(1, pkt(1));
    j.pop();
    assert_eq!(j.target(), 2 + 5);
    for _ in 0..=50 + 1 {
        j.pop();
    }
    assert!(j.idle());
    assert_eq!(j.target(), 2 + 2);
}

#[test]
fn a_backlog_plays_at_once_and_is_bounded() {
    let mut j = handset(200, 2000);
    for s in 0..1500 {
        j.push(s, pkt(s));
    }
    assert_eq!(seq_of(&j.pop()), Some(0));
    assert_eq!(j.excess(), 1499 - 10);
    let most = j.max_frames() as u32;
    assert_eq!(most, 3_000);
    for s in 1500..(most + 1600) {
        j.push(s, pkt(s));
    }
    assert_eq!(j.waiting(), most);
    assert!(j.counters.dropped > 0);
    // Play went on from the oldest kept.
    let first = seq_of(&j.pop()).unwrap();
    assert_eq!(first, 1600);
    // The desk keeps 2 s at most.
    assert_eq!(desk(40, 300).max_frames(), 100);
}

#[test]
fn ten_ms_frames_keep_the_same_times() {
    let mut j = handset(100, 2000);
    assert_eq!(j.target(), 5);
    j.set_unit(480);
    assert_eq!((j.target(), j.target_ms()), (10, 100));
    assert_eq!(j.max_frames(), 6_000);
    for s in 0..12 {
        j.push(s, pkt(s));
    }
    assert_eq!(j.waiting_ms(), 120);
    assert_eq!(seq_of(&j.pop()), Some(0));
    assert_eq!(j.excess_ms(), 10);
    // A stall of 15 frames (150 ms) grows it by 100 ms at most: 10 frames.
    for _ in 1..12 {
        j.pop();
    }
    for _ in 0..15 {
        j.pop();
    }
    j.push(12, pkt(12));
    assert_eq!(seq_of(&j.pop()), Some(12));
    assert_eq!(j.target_ms(), 200);
    // A low-latency start: 20 ms is two frames.
    let mut j = handset(20, 2000);
    j.set_unit(480);
    j.push(0, pkt(0));
    assert_eq!(j.pop(), Pop::Silence);
    assert_eq!(seq_of(&j.pop()), Some(0));
    // A time that isn't whole frames is rounded up: never less than asked.
    assert_eq!(handset(30, 2000).target(), 2);
}

#[test]
fn numbers_that_wrap_play_in_order() {
    let mut j = handset(60, 2000);
    for s in [u32::MAX - 1, u32::MAX, 0, 1] {
        j.push(s, pkt(s));
    }
    let got: Vec<_> = (0..4).map(|_| seq_of(&j.pop())).collect();
    assert_eq!(got, [Some(u32::MAX - 1), Some(u32::MAX), Some(0), Some(1)]);
    assert_eq!(j.counters.late, 0);
    assert_eq!(
        SeqExtend::extend(5, Some((1 << 32) + u64::from(u32::MAX))),
        (2 << 32) + 5
    );
    assert_eq!(SeqExtend::extend(u32::MAX, Some(2 << 32)), (2 << 32) - 1);
}

#[test]
fn a_replay_counting_from_zero_again_is_played() {
    let mut j = handset(20, 2000);
    for s in 0..5 {
        j.push(s, pkt(s));
    }
    for s in 0..5 {
        assert_eq!(seq_of(&j.pop()), Some(s));
    }
    // The replay ends; the next one counts from 0 on the same stream.
    j.end();
    j.pop();
    j.push(0, pkt(0));
    j.push(1, pkt(1));
    assert_eq!(seq_of(&j.pop()), Some(0));
    assert_eq!(seq_of(&j.pop()), Some(1));
    assert_eq!(j.counters.late, 0);
    // Without the end, a stream gone quiet takes a count started again too.
    for _ in 0..3 {
        j.pop();
    }
    j.push(0, pkt(0));
    assert_eq!(seq_of(&j.pop()), Some(0));
    // The desk's new talk counting from 0 again after the last one ended plays.
    let mut j = desk(20, 300);
    for s in 0..5 {
        j.push(s, pkt(s));
        assert_eq!(seq_of(&j.pop()), Some(s));
    }
    j.pop();
    j.push(0, pkt(0));
    assert_eq!(seq_of(&j.pop()), Some(0));
    assert_eq!(j.counters.late, 0);
}

#[test]
fn a_desk_talk_counting_from_zero_after_quiet_has_no_stale_excess() {
    let mut j = desk(20, 300);
    for s in 0..1000 {
        j.push(s, pkt(s));
        assert_eq!(seq_of(&j.pop()), Some(s));
    }
    // Quiet beyond IDLE_MS: the talk ended.
    for _ in 0..=j.count(IDLE_MS) + 1 {
        j.pop();
    }
    assert!(j.idle());
    // The next talk counts from 0: only its own frames wait.
    for s in 0..3 {
        j.push(s, pkt(s));
    }
    assert_eq!(seq_of(&j.pop()), Some(0));
    assert!(j.excess() <= 2, "excess {}", j.excess());
    assert_eq!(seq_of(&j.pop()), Some(1));
    assert_eq!(seq_of(&j.pop()), Some(2));
}
