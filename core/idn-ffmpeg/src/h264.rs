//! H.264/HEVC access units in Annex B: whether parameter sets are there, and putting them
//! in band on keyframes (for receivers that read no extradata: browsers, remote support).

use idn_open_protocol::codec::Encoded;

/// H.264/HEVC parameter sets with start codes (what goes in band); not AV1's `av1C`.
pub(crate) fn annex_b(x: &[u8]) -> bool {
    x.starts_with(&[0, 0, 0, 1]) || x.starts_with(&[0, 0, 1])
}

/// Whether an H.264 access unit already starts with its parameter sets (an SPS NAL, type
/// 7, among its first bytes).
pub(crate) fn has_sps(au: &[u8]) -> bool {
    au.windows(4)
        .take(64)
        .any(|w| w[..3] == [0, 0, 1] && w[3] & 0x1f == 7)
}

/// An H.264 access unit with its parameter sets in band on a keyframe (where the encoder
/// gave them only as extradata).
pub(crate) fn with_params(e: Encoded) -> Vec<u8> {
    if e.keyframe && !e.extra.is_empty() && !has_sps(&e.data) {
        let mut d = e.extra;
        d.extend_from_slice(&e.data);
        d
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
        assert!(annex_b(&sps) && !annex_b(&[1, 2, 3]));
    }
}
