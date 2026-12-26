//! H.264/HEVC access units in Annex B: whether parameter sets are there, and putting them
//! in band on keyframes (for receivers that read no extradata: browsers, remote support).

use idn_open_protocol::codec::Encoded;
use idn_open_protocol::hx;

/// H.264/HEVC parameter sets with start codes (what goes in band); not AV1's `av1C`.
pub(crate) fn annex_b(x: &[u8]) -> bool {
    x.starts_with(&[0, 0, 0, 1]) || x.starts_with(&[0, 0, 1])
}

/// An H.264 access unit with its parameter sets in band on a keyframe (where the encoder
/// gave them only as extradata), after its access unit delimiter if it has one.
pub(crate) fn with_params(e: Encoded) -> Vec<u8> {
    if e.keyframe && !e.extra.is_empty() && !hx::has_parameter_sets(&e.data, false) {
        hx::with_parameter_sets(&e.data, &e.extra, false)
    } else {
        e.data
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parameter_sets_go_in_band_once() {
        let sps = vec![0, 0, 0, 1, 0x67, 1, 2];
        let idr = vec![0, 0, 0, 1, 0x65, 9];
        let e = |keyframe, data: &[u8]| Encoded {
            data: data.to_vec(),
            keyframe,
            extra: sps.clone(),
            pts: None,
        };
        let mut both = sps.clone();
        both.extend_from_slice(&idr);
        assert_eq!(with_params(e(true, &idr)), both);
        assert_eq!(with_params(e(true, &both)), both, "already there");
        assert_eq!(with_params(e(false, &idr)), idr, "not on other pictures");
        // After the delimiter; and seen behind a long NAL unit (they went in ahead of the
        // delimiter, a second time).
        let aud = [0, 0, 0, 1, 9, 0x10];
        let sei = [&[0, 0, 0, 1, 6][..], &[5; 100]].concat();
        assert_eq!(
            with_params(e(true, &[&aud[..], &idr].concat())),
            [&aud[..], &both].concat()
        );
        let whole = [&aud[..], &sei, &both].concat();
        assert_eq!(with_params(e(true, &whole)), whole);
        assert!(annex_b(&sps) && !annex_b(&[1, 2, 3]));
    }
}
