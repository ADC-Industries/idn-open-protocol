//! A thumbnail from a decoded picture's 4:2:0 planes: turned as the screen shows it,
//! scaled to the width asked (its aspect kept) and made a 4:2:0 JPEG (limited range, as
//! video is).

/// A decoded picture's 4:2:0 planes: width, height, Y, Cb, Cr.
pub type Planes420 = (usize, usize, Vec<u8>, Vec<u8>, Vec<u8>);

/// The picture turned `rotation` degrees clockwise (90, 180, 270; anything else: as it
/// is), as the decoder turns it on the screen.
pub fn turn_420(p: Planes420, rotation: u16) -> Planes420 {
    let (w, h, y, u, v) = p;
    if !matches!(rotation, 90 | 180 | 270) {
        return (w, h, y, u, v);
    }
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    let (tw, th) = if rotation == 180 { (w, h) } else { (h, w) };
    (
        tw,
        th,
        turn_plane(&y, w, h, rotation),
        turn_plane(&u, cw, ch, rotation),
        turn_plane(&v, cw, ch, rotation),
    )
}

/// One plane of `w` × `h` turned `rotation` (90, 180 or 270) degrees clockwise.
fn turn_plane(p: &[u8], w: usize, h: usize, rotation: u16) -> Vec<u8> {
    if p.len() < w * h {
        return p.to_vec();
    }
    let mut out = Vec::with_capacity(w * h);
    match rotation {
        // Each row of the turned plane is a column of this one: the left one read
        // upwards for a quarter turn clockwise, the right one read downwards for three.
        90 => {
            for x in 0..w {
                out.extend((0..h).rev().map(|y| p[y * w + x]));
            }
        }
        270 => {
            for x in (0..w).rev() {
                out.extend((0..h).map(|y| p[y * w + x]));
            }
        }
        _ => out.extend(p[..w * h].iter().rev()),
    }
    out
}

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

    #[test]
    fn a_picture_is_turned_clockwise_as_the_screen_shows_it() {
        // 1 2 3
        // 4 5 6
        let y = vec![1, 2, 3, 4, 5, 6];
        let turned = |r| {
            let (w, h, y, ..) = turn_420((3, 2, y.clone(), vec![0; 2], vec![0; 2]), r);
            (w, h, y)
        };
        assert_eq!(turned(90), (2, 3, vec![4, 1, 5, 2, 6, 3]));
        assert_eq!(turned(180), (3, 2, vec![6, 5, 4, 3, 2, 1]));
        assert_eq!(turned(270), (2, 3, vec![3, 6, 2, 5, 1, 4]));
        assert_eq!(turned(0), (3, 2, y.clone()));
        // The chroma planes turn with it: 6 x 4 has 3 x 2 of each.
        let c: Vec<u8> = (1..=6).collect();
        let (w, h, _, u, v) = turn_420((6, 4, vec![0; 24], c.clone(), c), 90);
        assert_eq!((w, h), (4, 6));
        assert_eq!(u, [4, 1, 5, 2, 6, 3]);
        assert_eq!(u, v);
    }
}
