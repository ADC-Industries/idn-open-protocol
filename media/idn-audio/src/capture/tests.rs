use super::*;

#[test]
fn device_periods_are_powers_of_two() {
    for (block, want) in [
        (960, 1024),
        (480, 512),
        (96, 128),
        (882, 1024),
        (720, 512),
        (10, 32),
    ] {
        assert_eq!(nearest_pow2(block), want, "block {block}");
    }
}

/// The samples pass through exactly when the device has the rate sent and nothing is
/// corrected, whatever is captured.
#[test]
fn samples_pass_through_when_nothing_changes_them() {
    for (dev, out, ppm, through) in [
        (48_000, 48_000, 0.0, true),
        (48_000, 48_000, 1000.0, false),
        (44_100, 48_000, 0.0, false),
        (44_100, 48_000, 1000.0, false),
    ] {
        let cfg = CaptureConfig {
            max_correction_ppm: ppm,
            ..Default::default()
        };
        let r = chain(&cfg, dev, out, 2, 480).unwrap();
        assert_eq!(r.is_through(), through, "{dev} {out} {ppm}");
    }
}

/// The judgement of a device's rate, in the capture's stats and health while it lasts.
#[test]
fn a_rate_judged_is_the_captures_problem() {
    let state = State {
        health: Default::default(),
        live: Default::default(),
        stats: Mutex::new(CaptureStats {
            device: "null".into(),
            device_rate: 48_000,
            ..Default::default()
        }),
    };
    let line = state.rate_judged(Verdict::Fast(2.0), true);
    assert_eq!(state.stats().problem.as_deref(), Some(line.as_str()));
    let st = status_of(&state);
    assert_eq!(st.state, crate::DeviceState::Failing);
    assert_eq!(st.text, line);
    let line = state.rate_judged(Verdict::Back, true);
    assert!(line.contains("at its rate again"), "{line}");
    assert_eq!(state.stats().problem, None);
    assert_eq!(status_of(&state).state, crate::DeviceState::Running);
}
