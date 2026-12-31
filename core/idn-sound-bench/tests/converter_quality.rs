//! The present rate converter keeps to the figures the example `baseline_converter`
//! measured of it, with a little room. Shorter buffers than the example's.

// (The example reads more of the figures than this test does.)
#[allow(dead_code)]
#[path = "../examples/common/converter.rs"]
mod converter;

use converter::{Case, measure};

const LENGTH: usize = 16_384;

fn check(in_rate: u32, out_rate: u32) {
    let case = Case::rates(in_rate, out_rate);
    let f = measure(&case, LENGTH);
    let name = case.name();

    let delay = f.late().expect("the click is found");
    assert!(
        (delay - f.said_delay as f64).abs() < 3.0,
        "{name}: a delay of {delay} samples, said {}",
        f.said_delay
    );

    let low_tone = f.tones[0].expect("the tone is found");
    assert!(low_tone.thd_n_db < -125.0, "{name}: {low_tone:?}");
    // The two lower tones. The highest is near the filter's edge.
    for error in &f.level_errors[..2] {
        let error = error.expect("the tone is found");
        assert!(error.abs() < 0.01, "{name}: a level off by {error} dB");
    }
    let gain = f.gain_near_full.expect("the tone is found");
    assert!(gain.abs() < 0.01, "{name}: a gain of {gain} dB");
    let ripple = f.ripple.expect("the response is found");
    assert!(ripple < 0.3, "{name}: a ripple of {ripple} dB");
}

#[test]
fn from_44_1_to_48_khz_is_clean() {
    check(44_100, 48_000);
}

#[test]
fn from_48_to_44_1_khz_is_clean() {
    check(48_000, 44_100);
}
