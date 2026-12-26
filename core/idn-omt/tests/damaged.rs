//! Coded pictures cut short or changed on the way, as a bad or hostile source sends them: the
//! codec (C++, linked in) refuses them or makes a picture of them, and never harms the
//! program. In a program of its own, as a failure may end it. (Under a memory checker it tells
//! more: a read past the end goes unseen here.)

use idn_omt::vmx::{Profile, Vmx};

#[test]
fn a_cut_or_changed_frame_never_harms() {
    let (w, h) = (320usize, 180usize);
    // A picture with something in every block, and its alpha.
    let mut picture: Vec<u8> = (0..w * h * 3).map(|i| (i * 37 % 251) as u8).collect();
    let mut enc = Vmx::new(w, h, Profile::High, 709, 30).unwrap();
    let mut dec = Vmx::new(w, h, Profile::Standard, 709, 30).unwrap();
    // (A fixed seed: the same bytes at each run.)
    let mut seed = 0x9e37_79b9u32;
    let mut random = move |below: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed as usize % below
    };
    for interlaced in [false, true] {
        let (coded, preview) = enc.encode(&mut picture, true, interlaced).unwrap();
        let mut look = |data: &[u8]| {
            for alpha in [false, true] {
                if let Some(p) = dec.decode(data, alpha) {
                    assert_eq!(p.len(), w * h * if alpha { 3 } else { 2 });
                }
                if let Some((p, pw, ph)) = dec.decode_preview(data, alpha, interlaced) {
                    assert_eq!(p.len(), pw * ph * if alpha { 3 } else { 2 });
                }
            }
        };
        for cut in (0..64).chain([preview, preview + 1, coded.len() - 1]) {
            look(&coded[..cut.min(coded.len())]);
        }
        for _ in 0..100 {
            look(&coded[..random(coded.len())]);
            let mut changed = coded.clone();
            for _ in 0..=random(8) {
                let at = random(changed.len());
                changed[at] = random(256) as u8;
            }
            look(&changed);
            // The start, where the frame says what it holds.
            let mut changed = coded.clone();
            let at = random(64.min(changed.len()));
            changed[at] = random(256) as u8;
            look(&changed);
        }
        // What came before leaves it able to go on.
        assert!(dec.decode(&coded, true).is_some());
    }
}
