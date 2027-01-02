//! Pictures of two woven fields made whole ones: the two fields of an interlaced picture
//! were taken at two moments, so what moves shows as a comb. One picture a frame comes
//! out: one field kept, the other's lines rebuilt where the picture moved. For the
//! switcher's inputs and the file converter.

/// Deinterlaces one source's pictures one after another; keeps the last one (what didn't
/// change since is left in full detail).
#[derive(Default)]
pub struct Deinterlacer {
    /// Each plane as it came: this picture's, the last one's.
    planes: Vec<(Vec<u8>, Vec<u8>)>,
}

impl Deinterlacer {
    /// The last picture forgotten: the next isn't of the same source, or not the one after.
    pub fn restart(&mut self) {
        self.planes.clear();
    }

    /// Plane `k` of the next picture (`w` × `h` samples, packed) deinterlaced in place, the
    /// first field's lines kept: the top's (even lines) with `tff`, else the bottom's. Every
    /// plane once a picture.
    pub fn plane(&mut self, k: usize, data: &mut [u8], w: usize, h: usize, tff: bool) {
        if h < 3 || w == 0 || data.len() < w * h {
            return;
        }
        if self.planes.len() <= k {
            self.planes.resize_with(k + 1, Default::default);
        }
        let (now, last) = &mut self.planes[k];
        std::mem::swap(now, last);
        now.clear();
        now.extend_from_slice(&data[..w * h]);
        let last = (last.len() == w * h).then_some(&last[..]);
        rebuild(data, now, last, (w, h), tff);
    }
}

/// The other field's lines of `src` written into `out`. A sample that hasn't changed since
/// `prev` (nor its neighbours above and below) is kept as it is (a still part keeps its
/// full detail); one that moved is made from the lines above and below along the direction
/// they match best (an edge kept sharp), a little moved: half of each.
fn rebuild(out: &mut [u8], src: &[u8], prev: Option<&[u8]>, (w, h): (usize, usize), tff: bool) {
    for y in (usize::from(tff)..h).step_by(2) {
        // The kept lines around it (both of the kept field).
        let up = if y == 0 { 1 } else { y - 1 };
        let dn = if y + 1 < h { y + 1 } else { y - 1 };
        let (a, own, b) = (row(src, up, w), row(src, y, w), row(src, dn, w));
        let out = &mut out[y * w..][..w];
        let spatial = |x: usize| {
            let (l, r) = (x.saturating_sub(1), (x + 1).min(w - 1));
            between([a[l], a[x], a[r]], [b[l], b[x], b[r]])
        };
        let Some(p) = prev else {
            for (x, o) in out.iter_mut().enumerate() {
                *o = spatial(x) as u8;
            }
            continue;
        };
        let (pa, pown, pb) = (row(p, up, w), row(p, y, w), row(p, dn, w));
        for (x, o) in out.iter_mut().enumerate() {
            let moved = own[x]
                .abs_diff(pown[x])
                .max(a[x].abs_diff(pa[x]))
                .max(b[x].abs_diff(pb[x]));
            *o = if moved < 10 {
                own[x]
            } else if moved < 24 {
                ((i32::from(own[x]) + spatial(x) + 1) / 2) as u8
            } else {
                spatial(x) as u8
            };
        }
    }
}

/// Row `y` of a packed plane `w` wide.
fn row(p: &[u8], y: usize, w: usize) -> &[u8] {
    &p[y * w..][..w]
}

/// The sample between a line's three (`a`, above) and another's (`b`, below): straight up
/// and down unless a slant matches clearly better.
fn between(a: [u8; 3], b: [u8; 3]) -> i32 {
    let (a, b) = (a.map(i32::from), b.map(i32::from));
    let mut best = ((a[1] - b[1]).abs(), (a[1] + b[1] + 1) / 2);
    for (a, b) in [(a[0], b[2]), (a[2], b[0])] {
        if (a - b).abs() + 8 < best.0 {
            best = ((a - b).abs(), (a + b + 1) / 2);
        }
    }
    best.1
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Even lines 200, odd lines 50 (the second field elsewhere).
    fn comb(w: usize, h: usize) -> Vec<u8> {
        (0..h)
            .flat_map(|y| vec![if y % 2 == 0 { 200 } else { 50 }; w])
            .collect()
    }

    #[test]
    fn the_other_field_is_rebuilt_where_it_moved() {
        let (w, h) = (8, 8);
        let mut d = comb(w, h);
        Deinterlacer::default().plane(0, &mut d, w, h, true);
        assert!(d.iter().all(|&v| v == 200), "{d:?}");
        // Bottom field first: the odd lines kept.
        let mut b = comb(w, h);
        Deinterlacer::default().plane(0, &mut b, w, h, false);
        assert!(b.iter().all(|&v| v == 50), "{b:?}");
    }

    #[test]
    fn a_still_picture_keeps_its_detail() {
        let (w, h) = (8, 8);
        let still: Vec<u8> = (0..w * h).map(|i| (i * 3 % 256) as u8).collect();
        let mut one = Deinterlacer::default();
        one.plane(0, &mut still.clone(), w, h, true);
        let mut s = still.clone();
        one.plane(0, &mut s, w, h, true);
        assert_eq!(s, still);
        // Another source's picture is not compared with it.
        one.restart();
        let mut s = comb(w, h);
        one.plane(0, &mut s, w, h, true);
        assert!(s.iter().all(|&v| v == 200));
    }

    /// Planes of other sizes, odd ones too, one after another: nothing read outside.
    #[test]
    fn sizes_change_and_edges_hold() {
        let mut one = Deinterlacer::default();
        for (w, h) in [(1, 3), (5, 7), (5, 7), (3, 2), (4, 4)] {
            let mut d = comb(w, h);
            one.plane(0, &mut d, w, h, true);
            one.plane(1, &mut d, w, h, false);
        }
    }
}
