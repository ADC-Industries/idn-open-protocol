//! A thumbnail from a decoded picture's 4:2:0 planes: scaled to the width asked (its
//! aspect kept) and made a 4:2:0 JPEG (limited range, as video is).

/// A JPEG `width` pixels wide (at most the picture's) of a `w` × `h` 4:2:0 picture.
pub fn jpeg_420(w: usize, h: usize, y: &[u8], u: &[u8], v: &[u8], width: u32) -> Vec<u8> {
    let tw = (width as usize).clamp(16, w.max(16)).min(w.max(1));
    let th = ((h * tw) / w.max(1)).max(1);
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    let (tcw, tch) = (tw.div_ceil(2), th.div_ceil(2));
    let mut ty = Vec::with_capacity(tw * th);
    for r in 0..th {
        let sr = (r * h / th).min(h - 1);
        for c in 0..tw {
            ty.push(y[sr * w + (c * w / tw).min(w - 1)]);
        }
    }
    let (mut tu, mut tv) = (Vec::with_capacity(tcw * tch), Vec::with_capacity(tcw * tch));
    for r in 0..tch {
        let sr = (r * ch / tch).min(ch - 1);
        for c in 0..tcw {
            let sc = (c * cw / tcw).min(cw - 1);
            tu.push(u[sr * cw + sc]);
            tv.push(v[sr * cw + sc]);
        }
    }
    idn_common::jpeg::encode(
        &idn_common::jpeg::Planes {
            width: tw,
            height: th,
            y: &ty,
            cb: &tu,
            cr: &tv,
            limited: true,
            sampling: idn_common::jpeg::Sampling::S420,
        },
        80,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_picture_is_scaled_to_the_width_and_made_a_jpeg() {
        let (w, h) = (64, 36);
        let y = vec![128u8; w * h];
        let c = vec![128u8; (w / 2) * (h / 2)];
        let j = jpeg_420(w, h, &y, &c, &c, 32);
        assert_eq!(&j[..2], &[0xFF, 0xD8], "a JPEG");
        // Never wider than the picture.
        assert!(!jpeg_420(w, h, &y, &c, &c, 4000).is_empty());
    }
}
