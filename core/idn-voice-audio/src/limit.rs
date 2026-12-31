//! Talkers summed at unity may pass full scale: held under it, never wrapped or hard-clipped
//! ([`soft_clip`]).

/// Where the soft clip starts bending (and the most it gives is a tenth above it).
pub const SOFT_CLIP_KNEE: f32 = 0.9;

/// Samples above [`SOFT_CLIP_KNEE`] bent softly (tanh) towards full scale, in place.
pub fn soft_clip(x: &mut [f32]) {
    let room = 1.0 - SOFT_CLIP_KNEE;
    for m in x.iter_mut() {
        if m.abs() > SOFT_CLIP_KNEE {
            *m = m.signum() * (SOFT_CLIP_KNEE + room * ((m.abs() - SOFT_CLIP_KNEE) / room).tanh());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_soft_clip_bends_only_above_its_knee() {
        let mut x = [0.5, -0.9, 1.5, -3.0];
        soft_clip(&mut x);
        assert_eq!(&x[..2], &[0.5, -0.9]);
        assert!(x[2] > 0.9 && x[2] < 1.0, "{}", x[2]);
        assert!(x[3] < -0.9 && x[3] >= -1.0, "{}", x[3]);
    }
}
